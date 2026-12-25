//! Multi-format normalizer, searchable PDF synthesizer & PaperForge ingestion adapter.
//!
//! Solves the mixed-format ingestion problem where PaperForge & Zotero expect PDF
//! attachments (`contentType == "application/pdf"`), while upstream OA/TDM/publisher
//! lanes frequently deliver higher-fidelity **JATS XML** (NCBI PMC, Europe PMC,
//! Elsevier/Springer TDM) or **publisher HTML fulltext** (Bone & Joint, etc.).
//!
//! Architecture (verified against `PaperForge`, `PaperForge-ocr`, and `Paper_ingest`):
//! 1. **Structure-Preserving Extraction (`CanonicalFulltext`)**:
//!    - Parses JATS XML and semantic HTML into a unified `CanonicalFulltext`
//!      (`canonical.json`), clean GFM `fulltext.md`, and `PaperForge-ocr`
//!      `PreParsedProvider`-compatible `blocks.raw.jsonl` (so PaperForge can
//!      bypass cloud/GPU PDF OCR completely when structured XML/HTML is available).
//!    - Supports optional PDF text-layer -> Markdown extraction (`--md`) for
//!      native publisher PDFs.
//! 2. **Two-Tier Searchable PDF Synthesis (`synthesize_pdf_from_canonical` / `ensure_pdf`)**:
//!    - Tier A (Optional): High-typography HTML -> headless Chromium CDP
//!      `Page.printToPDF` via [`BrowserManager::print_html_to_pdf`] when browser
//!      rendering is enabled and available.
//!    - Tier B (Always-available pure-Rust fallback): Multi-page, text-selectable,
//!      metadata-tagged PDF generator built directly with `lopdf` (zero browser
//!      process, passes [`crate::verify::verify_pdf`] and Zotero/PyMuPDF checks).
//! 3. **PaperForge Export Bundle (`export_for_paperforge`)**:
//!    - Produces `paperforge-manifest.v2.json` alongside original
//!      artifacts, synthesized/native PDFs (`zotero_attach_path`), `canonical.json`,
//!      `fulltext.md`, `blocks.raw.jsonl`, and discovered supplementary files.

use crate::browser_manager::BrowserManager;
use crate::domain::{Format, FormatAdaptationInfo, PaperRef, PaperResult, Verification};
use crate::error::{FetchError, Result};
use crate::verify;
use lopdf::{Dictionary, Document, Object, StringFormat};
use scraper::{ElementRef, Html, Selector};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const CANONICAL_FULLTEXT_SCHEMA: &str = "paperforge.canonical_fulltext.v1";
pub const EXPORT_BUNDLE_SCHEMA: &str = "paperforge.import_bundle.v2";

/// Origin of the PDF artifact associated with a fetched paper.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum PdfOrigin {
    NativePublisherPdf,
    SynthesizedFromJatsXml,
    SynthesizedFromHtml,
}

impl PdfOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NativePublisherPdf => "native_publisher_pdf",
            Self::SynthesizedFromJatsXml => "synthesized_from_jats_xml",
            Self::SynthesizedFromHtml => "synthesized_from_html",
        }
    }
}

/// Engine used to produce the PDF artifact.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum PdfSynthEngine {
    NativeExisting,
    BrowserPrintToPdf,
    LopdfPureRust,
}

impl PdfSynthEngine {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NativeExisting => "native_existing",
            Self::BrowserPrintToPdf => "browser_print_to_pdf",
            Self::LopdfPureRust => "lopdf_pure_rust",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CanonicalAuthor {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub affiliation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orcid: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CanonicalParagraph {
    pub id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_locator: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CanonicalSection {
    pub id: String,
    pub level: u8,
    pub heading: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sec_type: Option<String>,
    #[serde(default)]
    pub paragraphs: Vec<CanonicalParagraph>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subsections: Vec<CanonicalSection>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub content_order: Vec<SectionItem>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SectionItem {
    Paragraph(usize),
    Subsection(usize),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CanonicalTable {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    #[serde(default)]
    pub headers: Vec<String>,
    #[serde(default)]
    pub rows: Vec<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_html: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CanonicalFigure {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graphic_href: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CanonicalReference {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub citation_number: Option<String>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pmid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<String>,
}

/// Structure-preserving representation of an academic article extracted from
/// JATS XML, publisher HTML, or a text-layer PDF. Inline semantics and some
/// image/equation details may be incomplete.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CanonicalFulltext {
    pub schema: String,
    pub source_format: Format,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_sha256: Option<String>,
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
    pub authors: Vec<CanonicalAuthor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abstract_text: Option<String>,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub sections: Vec<CanonicalSection>,
    #[serde(default)]
    pub tables: Vec<CanonicalTable>,
    #[serde(default)]
    pub figures: Vec<CanonicalFigure>,
    #[serde(default)]
    pub references: Vec<CanonicalReference>,
    pub provenance_note: String,
}

#[derive(Debug, Clone, Default)]
pub struct EnsurePdfOptions {
    /// Attempt headless Chrome `Page.printToPDF` first when a `BrowserManager`
    /// is supplied, falling back automatically to pure-Rust `lopdf` synthesis.
    pub prefer_browser: bool,
    /// Overwrite an existing synthesized `.pdf` if already present on disk.
    pub overwrite: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EnsuredPdf {
    pub pdf_path: PathBuf,
    pub sha256: String,
    pub bytes: u64,
    pub origin: PdfOrigin,
    pub engine: PdfSynthEngine,
    pub verification: Verification,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_json_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fulltext_md_path: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct ExportBundleOptions {
    /// Copy original/synthesized files into `<bundle_dir>/papers/<stem>/`
    /// (true by default for self-contained portable PaperForge import bundles).
    pub copy_artifacts: bool,
    /// Extract `canonical.json`, `fulltext.md`, and `blocks.raw.jsonl` even for
    /// native PDFs via text-layer extraction (`--md`).
    pub extract_pdf_markdown: bool,
    /// Try headless Chrome `Page.printToPDF` first when `BrowserManager` is supplied.
    pub prefer_browser_pdf: bool,
    /// Include sibling supplementary files (`*_SI.*`, `*_supp*`, etc.).
    pub discover_supplementary: bool,
}

impl Default for ExportBundleOptions {
    fn default() -> Self {
        Self {
            copy_artifacts: true,
            extract_pdf_markdown: true,
            prefer_browser_pdf: false,
            discover_supplementary: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PaperForgeExportItem {
    pub key: String,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u16>,
    pub original_format: Format,
    pub original_path: PathBuf,
    pub original_sha256: String,
    pub pdf_path: PathBuf,
    pub pdf_sha256: String,
    pub pdf_origin: PdfOrigin,
    pub pdf_engine: PdfSynthEngine,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synthesized_pdf_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_json_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fulltext_md_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocks_raw_jsonl_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supplementary_files: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zotero_key: Option<String>,
    /// Path that Zotero 10+ / PaperForge `pdf_resolver` should attach (`contentType: application/pdf`).
    pub zotero_attach_path: PathBuf,
    pub paperforge_ready: bool,
    /// True when structured artifacts (`blocks.raw.jsonl` + `fulltext.md`)
    /// allow PaperForge-ocr (`PreParsedProvider`) to bypass remote/GPU PDF OCR.
    pub ocr_bypass_recommended: bool,
    pub verification: Verification,
}

impl PaperForgeExportItem {
    pub fn to_format_adaptation_info(&self) -> FormatAdaptationInfo {
        FormatAdaptationInfo {
            original_format: Some(self.original_format),
            pdf_origin: Some(self.pdf_origin.as_str().to_string()),
            synthesized_pdf_path: self.synthesized_pdf_path.clone(),
            canonical_json_path: self.canonical_json_path.clone(),
            fulltext_md_path: self.fulltext_md_path.clone(),
            paperforge_ready: self.paperforge_ready,
            si_paths: self.supplementary_files.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PaperForgeSkippedItem {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doi: Option<String>,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PaperForgeExportBundle {
    pub schema: String,
    pub generated_at_epoch_secs: u64,
    pub bundle_dir: PathBuf,
    pub manifest_path: PathBuf,
    pub count: usize,
    pub ready_count: usize,
    pub synthesized_pdf_count: usize,
    pub items: Vec<PaperForgeExportItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<PaperForgeSkippedItem>,
}

// ---------------------------------------------------------------------------
// Public extraction entry points
// ---------------------------------------------------------------------------

/// Extract [`CanonicalFulltext`] from a verified file on disk.
pub fn extract_canonical(
    path: &Path,
    format: Format,
    expected: Option<&PaperRef>,
) -> Result<CanonicalFulltext> {
    let bytes = std::fs::read(path)?;
    extract_canonical_bytes(&bytes, format, expected)
}

/// Extract [`CanonicalFulltext`] from verified raw bytes in `format`.
pub fn extract_canonical_bytes(
    bytes: &[u8],
    format: Format,
    expected: Option<&PaperRef>,
) -> Result<CanonicalFulltext> {
    match format {
        Format::JatsXml => extract_canonical_from_jats(bytes, expected),
        Format::Html => extract_canonical_from_html(bytes, expected),
        Format::Pdf => extract_canonical_from_pdf_bytes(bytes, expected),
    }
}

/// Structure-preserving extractor for common JATS content (`<article>`, `<front>`,
/// `<body>`, `<sec>`, `<p>`, `<table-wrap>`, `<fig>`, `<ref-list>`).
pub fn extract_canonical_from_jats(
    bytes: &[u8],
    expected: Option<&PaperRef>,
) -> Result<CanonicalFulltext> {
    let raw = String::from_utf8_lossy(bytes);
    if crate::domain::looks_like_html(bytes) {
        return Err(FetchError::Verification(
            "expected JATS XML, received HTML".into(),
        ));
    }
    let root = parse_xml_root(&raw).ok_or_else(|| {
        FetchError::Verification("unable to locate XML root element in JATS payload".into())
    })?;

    let source_sha256 = Some(sha256_hex(bytes));
    let article = find_descendant_ci(&root, &["article", "tei", "tei.2"]).unwrap_or(&root);

    let doi = find_article_id(article, "doi")
        .or_else(|| expected.and_then(|p| p.doi.clone()))
        .map(|s| s.to_ascii_lowercase());
    let pmid = find_article_id(article, "pmid").or_else(|| expected.and_then(|p| p.pmid.clone()));
    let pmcid = find_article_id(article, "pmc")
        .or_else(|| find_article_id(article, "pmcid"))
        .or_else(|| expected.and_then(|p| p.pmcid.clone()));

    let title = first_child_path_text(
        article,
        &["front", "article-meta", "title-group", "article-title"],
    )
    .or_else(|| first_descendant_text(article, "article-title"))
    .or_else(|| expected.and_then(|p| p.title.clone()))
    .filter(|s| !s.is_empty())
    .unwrap_or_else(|| fallback_title(expected));

    let journal = first_child_path_text(
        article,
        &[
            "front",
            "journal-meta",
            "journal-title-group",
            "journal-title",
        ],
    )
    .or_else(|| first_descendant_text(article, "journal-title"));

    let year = extract_jats_year(article).or_else(|| expected.and_then(|p| p.year));
    let authors = extract_jats_authors(article);
    let keywords = extract_jats_keywords(article);
    let abstract_text = extract_jats_abstract(article);

    let mut tables = Vec::new();
    let mut figures = Vec::new();
    let mut sections = Vec::new();
    let mut para_seq = 0usize;
    let mut sec_seq = 0usize;

    if let Some(body) = find_child_ci(article, "body") {
        let mut root_paras = Vec::new();
        for child in body.element_children() {
            match child.name_ci() {
                Some("sec") => {
                    if is_jats_ref_list_sec(child) {
                        continue;
                    }
                    let extracted = extract_jats_sec(
                        child,
                        1,
                        &mut sec_seq,
                        &mut para_seq,
                        &mut tables,
                        &mut figures,
                    );
                    if !extracted.paragraphs.is_empty() || !extracted.subsections.is_empty() {
                        sections.push(extracted);
                    }
                }
                Some("p") => {
                    let txt = collapse_ws(&child.inner_text());
                    if !txt.is_empty() {
                        para_seq += 1;
                        root_paras.push(CanonicalParagraph {
                            id: format!("p_{para_seq:03}"),
                            text: txt,
                            source_locator: Some("/article/body/p".into()),
                        });
                    }
                }
                Some("table-wrap") => {
                    if let Some(tbl) = extract_jats_table_wrap(child, tables.len() + 1) {
                        tables.push(tbl);
                    }
                }
                Some("fig") => {
                    if let Some(fig) = extract_jats_fig(child, figures.len() + 1) {
                        figures.push(fig);
                    }
                }
                _ => {}
            }
        }
        if !root_paras.is_empty() {
            sections.insert(
                0,
                CanonicalSection {
                    id: "sec_0".into(),
                    level: 1,
                    heading: "Body".into(),
                    sec_type: None,
                    paragraphs: root_paras,
                    subsections: Vec::new(),
                    content_order: Vec::new(),
                },
            );
        }
    }

    // Collect any remaining table-wraps or figs placed in <back> or floats-group
    collect_jats_floats(article, &mut tables, &mut figures);
    let references = extract_jats_references(article);

    if sections.is_empty() && abstract_text.is_none() && title.trim().is_empty() {
        return Err(FetchError::Verification(
            "JATS XML contained no extractable title, abstract, or body sections".into(),
        ));
    }

    let provenance_note = build_provenance_note(Format::JatsXml, doi.as_deref(), pmcid.as_deref());
    Ok(CanonicalFulltext {
        schema: CANONICAL_FULLTEXT_SCHEMA.into(),
        source_format: Format::JatsXml,
        source_sha256,
        doi,
        pmid,
        pmcid,
        arxiv_id: expected.and_then(|p| p.arxiv_id.clone()),
        title,
        authors,
        journal,
        year,
        abstract_text,
        keywords,
        sections,
        tables,
        figures,
        references,
        provenance_note,
    })
}

/// Structure-preserving extractor for verified publisher HTML fulltext,
/// using Obsidian-Web-Clipper-Templates publisher DOM rules, JSON-LD, Highwire
/// `<meta>` tags, and noise stripping.
pub fn extract_canonical_from_html(
    bytes: &[u8],
    expected: Option<&PaperRef>,
) -> Result<CanonicalFulltext> {
    extract_canonical_from_html_with_url(bytes, expected, None)
}

/// Structure-preserving extractor for verified publisher HTML fulltext with an
/// optional `source_url` hint for publisher DOM profile selection (ScienceDirect,
/// Wiley, Springer Nature, BMJ, Oxford Academic, LWW, Bone & Joint).
pub fn extract_canonical_from_html_with_url(
    bytes: &[u8],
    expected: Option<&PaperRef>,
    source_url: Option<&str>,
) -> Result<CanonicalFulltext> {
    if crate::domain::looks_like_pdf(bytes) {
        return Err(FetchError::Verification(
            "expected HTML fulltext, received PDF bytes".into(),
        ));
    }
    let raw = String::from_utf8_lossy(bytes);
    let doc = Html::parse_document(&raw);
    let source_sha256 = Some(sha256_hex(bytes));
    let profile = detect_publisher_html_profile(&doc, source_url);
    let json_ld = extract_json_ld_metadata(&doc);

    let doi = first_meta_content(
        &doc,
        &[
            "citation_doi",
            "prism.doi",
            "dc.identifier",
            "DC.Identifier",
        ],
    )
    .and_then(|v| normalize_doi_candidate(&v))
    .or_else(|| json_ld.doi.clone())
    .or_else(|| expected.and_then(|p| p.doi.clone()))
    .map(|s| s.to_ascii_lowercase());

    let pmid = first_meta_content(&doc, &["citation_pmid"])
        .or_else(|| expected.and_then(|p| p.pmid.clone()));
    let pmcid = first_meta_content(&doc, &["citation_pmcid"])
        .or_else(|| expected.and_then(|p| p.pmcid.clone()));

    let title = first_meta_content(&doc, &["citation_title", "dc.title", "DC.Title"])
        .or_else(|| json_ld.title.clone())
        .or_else(|| first_selector_text(&doc, profile.title_selector()))
        .or_else(|| first_meta_property(&doc, &["og:title"]))
        .or_else(|| first_selector_text(&doc, "article h1, main h1, h1.article-title, h1"))
        .or_else(|| first_selector_text(&doc, "title"))
        .or_else(|| expected.and_then(|p| p.title.clone()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_title(expected));

    let mut authors = extract_html_authors(&doc);
    if authors.is_empty() && !json_ld.authors.is_empty() {
        authors = json_ld.authors.clone();
    }
    if authors.is_empty() {
        authors = extract_publisher_dom_authors(&doc, profile);
    }

    let journal = first_meta_content(
        &doc,
        &[
            "citation_journal_title",
            "prism.publicationName",
            "citation_publisher",
        ],
    )
    .or_else(|| json_ld.journal.clone());
    let year = first_meta_content(
        &doc,
        &[
            "citation_publication_date",
            "citation_date",
            "prism.publicationDate",
            "dc.date",
        ],
    )
    .and_then(|s| extract_year_from_str(&s))
    .or(json_ld.year)
    .or_else(|| expected.and_then(|p| p.year));

    let mut keywords = extract_html_keywords(&doc);
    if keywords.is_empty() && !json_ld.keywords.is_empty() {
        keywords = json_ld.keywords.clone();
    }
    let mut abstract_text = first_meta_content(
        &doc,
        &["citation_abstract", "dc.description", "description"],
    )
    .filter(|s| s.len() >= 40)
    .or_else(|| json_ld.abstract_text.clone().filter(|s| s.len() >= 40));

    let container = select_primary_html_container_for_profile(&doc, profile).ok_or_else(|| {
        FetchError::Verification("HTML document has no readable content container".into())
    })?;

    let mut state = HtmlWalkState::new(&title);
    walk_html_element(container, &mut state);
    state.flush_open_sections();

    if abstract_text.is_none() && !state.abstract_parts.is_empty() {
        abstract_text = Some(state.abstract_parts.join("\n\n"));
    }

    if state.sections.is_empty() && !state.loose_paragraphs.is_empty() {
        state.sections.push(CanonicalSection {
            id: "sec_1".into(),
            level: 1,
            heading: "Full Text".into(),
            sec_type: None,
            paragraphs: std::mem::take(&mut state.loose_paragraphs),
            subsections: Vec::new(),
            content_order: Vec::new(),
        });
    } else if !state.loose_paragraphs.is_empty() {
        state.sections.insert(
            0,
            CanonicalSection {
                id: "sec_0".into(),
                level: 1,
                heading: "Introduction".into(),
                sec_type: Some("intro".into()),
                paragraphs: std::mem::take(&mut state.loose_paragraphs),
                subsections: Vec::new(),
                content_order: Vec::new(),
            },
        );
    }

    if state.sections.is_empty() && abstract_text.is_none() {
        return Err(FetchError::Verification(
            "HTML fulltext contained no extractable body sections or abstract".into(),
        ));
    }
    let body_word_count: usize = state
        .sections
        .iter()
        .flat_map(|s| s.paragraphs.iter())
        .map(|p| p.text.split_whitespace().count())
        .sum();
    let raw_lower = raw.to_ascii_lowercase();
    if is_paywall_or_nav_boilerplate(&raw_lower) && body_word_count < 120 {
        return Err(FetchError::Verification(
            "HTML contains paywall/navigation boilerplate without full article body".into(),
        ));
    }

    let provenance_note = build_provenance_note(Format::Html, doi.as_deref(), pmcid.as_deref());
    Ok(CanonicalFulltext {
        schema: CANONICAL_FULLTEXT_SCHEMA.into(),
        source_format: Format::Html,
        source_sha256,
        doi,
        pmid,
        pmcid,
        arxiv_id: expected.and_then(|p| p.arxiv_id.clone()),
        title,
        authors,
        journal,
        year,
        abstract_text,
        keywords,
        sections: state.sections,
        tables: state.tables,
        figures: state.figures,
        references: state.references,
        provenance_note,
    })
}

/// Extract text-layer [`CanonicalFulltext`] from a native PDF on disk (`--md`).
pub fn extract_canonical_from_pdf(
    path: &Path,
    expected: Option<&PaperRef>,
) -> Result<CanonicalFulltext> {
    let bytes = std::fs::read(path)?;
    extract_canonical_from_pdf_bytes(&bytes, expected)
}

/// Extract text-layer [`CanonicalFulltext`] from PDF bytes (`--md`).
pub fn extract_canonical_from_pdf_bytes(
    bytes: &[u8],
    expected: Option<&PaperRef>,
) -> Result<CanonicalFulltext> {
    if !crate::domain::looks_like_pdf(bytes) {
        return Err(FetchError::Verification("not a valid PDF payload".into()));
    }
    let doc = Document::load_mem(bytes)
        .map_err(|e| FetchError::Verification(format!("cannot parse PDF: {e}")))?;
    let pages_map = doc.get_pages();
    if pages_map.is_empty() {
        return Err(FetchError::Verification("PDF has 0 pages".into()));
    }

    let mut page_texts: Vec<(u32, String)> = Vec::with_capacity(pages_map.len());
    let mut any_text = false;
    for &page_num in pages_map.keys() {
        let extracted = doc.extract_text(&[page_num]).unwrap_or_default();
        if !extracted.trim().is_empty() {
            any_text = true;
        }
        page_texts.push((page_num, extracted));
    }

    if !any_text {
        let fallback = pdf_extract::extract_text_from_mem(bytes).unwrap_or_default();
        if !fallback.trim().is_empty() {
            page_texts.clear();
            page_texts.push((1, fallback));
            any_text = true;
        }
    }

    if !any_text {
        return Err(FetchError::Verification(
            "PDF has no embedded text layer (scanned PDF requires PaperForge-ocr)".into(),
        ));
    }

    let title = extract_pdf_info_string(&doc, b"Title")
        .filter(|s| !s.trim().is_empty())
        .or_else(|| expected.and_then(|p| p.title.clone()))
        .unwrap_or_else(|| fallback_title(expected));

    let doi = expected.and_then(|p| p.doi.clone()).or_else(|| {
        page_texts
            .iter()
            .take(2)
            .find_map(|(_, t)| extract_doi_from_text(t))
    });

    let mut sections = Vec::with_capacity(page_texts.len());
    let mut para_seq = 0usize;
    for (page_num, text) in page_texts {
        let paragraphs: Vec<CanonicalParagraph> = split_pdf_page_paragraphs(&text)
            .into_iter()
            .map(|p| {
                para_seq += 1;
                CanonicalParagraph {
                    id: format!("p_{para_seq:03}"),
                    text: p,
                    source_locator: Some(format!("pdf:page:{page_num}")),
                }
            })
            .collect();
        if !paragraphs.is_empty() {
            sections.push(CanonicalSection {
                id: format!("page_{page_num}"),
                level: 1,
                heading: format!("Page {page_num}"),
                sec_type: Some("pdf_page".into()),
                paragraphs,
                subsections: Vec::new(),
                content_order: Vec::new(),
            });
        }
    }

    Ok(CanonicalFulltext {
        schema: CANONICAL_FULLTEXT_SCHEMA.into(),
        source_format: Format::Pdf,
        source_sha256: Some(sha256_hex(bytes)),
        doi: doi.clone(),
        pmid: expected.and_then(|p| p.pmid.clone()),
        pmcid: expected.and_then(|p| p.pmcid.clone()),
        arxiv_id: expected.and_then(|p| p.arxiv_id.clone()),
        title,
        authors: Vec::new(),
        journal: None,
        year: expected.and_then(|p| p.year),
        abstract_text: None,
        keywords: Vec::new(),
        sections,
        tables: Vec::new(),
        figures: Vec::new(),
        references: Vec::new(),
        provenance_note: build_provenance_note(Format::Pdf, doi.as_deref(), None),
    })
}

// ---------------------------------------------------------------------------
// Markdown, PaperForge-ocr blocks.raw.jsonl & Printable HTML renderers
// ---------------------------------------------------------------------------

/// Render a [`CanonicalFulltext`] into clean GitHub-Flavored Markdown (`fulltext.md`)
/// suitable for PaperForge RAG chunking, LLM reading, and Obsidian notes.
pub fn render_markdown(canonical: &CanonicalFulltext) -> String {
    let mut out = String::with_capacity(8192);
    let _ = writeln!(out, "# {}\n", canonical.title.trim());

    if !canonical.authors.is_empty() {
        let names: Vec<&str> = canonical.authors.iter().map(|a| a.name.as_str()).collect();
        let _ = writeln!(out, "- **Authors:** {}", names.join(", "));
    }
    if let Some(journal) = &canonical.journal {
        let _ = writeln!(out, "- **Journal:** {journal}");
    }
    if let Some(year) = canonical.year {
        let _ = writeln!(out, "- **Year:** {year}");
    }
    if let Some(doi) = &canonical.doi {
        let _ = writeln!(out, "- **DOI:** {doi}");
    }
    if let Some(pmcid) = &canonical.pmcid {
        let _ = writeln!(out, "- **PMCID:** {pmcid}");
    }
    if let Some(pmid) = &canonical.pmid {
        let _ = writeln!(out, "- **PMID:** {pmid}");
    }
    let _ = writeln!(
        out,
        "- **Source Provenance:** {}\n",
        canonical.provenance_note
    );

    if !canonical.keywords.is_empty() {
        let _ = writeln!(out, "**Keywords:** {}\n", canonical.keywords.join("; "));
    }

    if let Some(abs) = &canonical.abstract_text {
        let _ = writeln!(out, "## Abstract\n\n{}\n", abs.trim());
    }

    for sec in &canonical.sections {
        render_md_section(&mut out, sec);
    }

    if !canonical.tables.is_empty() {
        let _ = writeln!(out, "## Tables\n");
        for tbl in &canonical.tables {
            let label = tbl.label.as_deref().unwrap_or(&tbl.id);
            match &tbl.caption {
                Some(cap) if !cap.is_empty() => {
                    let _ = writeln!(out, "### {label}: {cap}\n");
                }
                _ => {
                    let _ = writeln!(out, "### {label}\n");
                }
            }
            if !tbl.headers.is_empty() || !tbl.rows.is_empty() {
                render_md_table(&mut out, tbl);
                out.push('\n');
            }
        }
    }

    if !canonical.figures.is_empty() {
        let _ = writeln!(out, "## Figures\n");
        for fig in &canonical.figures {
            let label = fig.label.as_deref().unwrap_or(&fig.id);
            let cap = fig.caption.as_deref().unwrap_or("");
            let _ = writeln!(out, "- **{label}:** {cap}");
        }
        out.push('\n');
    }

    if !canonical.references.is_empty() {
        let _ = writeln!(out, "## References\n");
        for (idx, r) in canonical.references.iter().enumerate() {
            let num = r
                .citation_number
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .unwrap_or_else(|| format!("{}.", idx + 1));
            let prefix = if num.ends_with('.') || num.starts_with('[') {
                num
            } else {
                format!("{num}.")
            };
            let _ = writeln!(out, "{prefix} {}", r.text.trim());
        }
        out.push('\n');
    }

    out
}

/// Emit JSONL rows directly consumable by `PaperForge-ocr`'s `PreParsedProvider`
/// (`canonical/blocks.raw.jsonl`), allowing PaperForge to skip PDF OCR and run
/// its L2–L5 structure-tree & memory indexing directly on structure-preserving XML/HTML blocks.
pub fn render_paperforge_ocr_blocks_jsonl(canonical: &CanonicalFulltext, paper_id: &str) -> String {
    let mut rows: Vec<serde_json::Value> = Vec::new();
    let mut order: usize = 0;
    let mut page: usize = 1;
    let mut y_cursor: f64 = 0.06;

    let mut push_block = |raw_label: &str, text: &str, height_hint: f64| {
        let clean = text.trim();
        if clean.is_empty() {
            return;
        }
        if y_cursor + height_hint > 0.94 {
            page += 1;
            y_cursor = 0.06;
        }
        let y0 = y_cursor.min(0.92);
        let y1 = (y0 + height_hint).min(0.96);
        let bid = format!("p{page}_b{order}");
        rows.push(serde_json::json!({
            "paper_id": paper_id,
            "page": page,
            "block_id": bid,
            "raw_label": raw_label,
            "raw_order": order,
            "bbox": [0.07 * 612.0, (y0 * 792.0 * 10000.0).round() / 10000.0, 0.93 * 612.0, (y1 * 792.0 * 10000.0).round() / 10000.0],
            "text": clean,
            "page_width": 612.0,
            "page_height": 792.0,
            "layout": "synthetic",
            "source": format_as_str(canonical.source_format),
        }));
        order += 1;
        y_cursor = y1 + 0.015;
    };

    push_block("doc_title", &canonical.title, 0.06);
    if !canonical.authors.is_empty() {
        let auth = canonical
            .authors
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        push_block("text", &auth, 0.03);
    }
    if let Some(doi) = &canonical.doi {
        push_block("text", &format!("DOI: {doi}"), 0.02);
    }
    if let Some(abs) = &canonical.abstract_text {
        push_block("abstract", abs, 0.12);
    }

    fn walk_sec<F: FnMut(&str, &str, f64)>(sec: &CanonicalSection, emit: &mut F) {
        emit("paragraph_title", &sec.heading, 0.035);
        if sec.content_order.is_empty() {
            for p in &sec.paragraphs {
                let est = (0.04 + (p.text.len() as f64 / 1200.0) * 0.12).min(0.28);
                emit("text", &p.text, est);
            }
            for sub in &sec.subsections {
                walk_sec(sub, emit);
            }
        } else {
            for item in &sec.content_order {
                match *item {
                    SectionItem::Paragraph(i) => {
                        if let Some(p) = sec.paragraphs.get(i) {
                            let est = (0.04 + (p.text.len() as f64 / 1200.0) * 0.12).min(0.28);
                            emit("text", &p.text, est);
                        }
                    }
                    SectionItem::Subsection(i) => {
                        if let Some(sub) = sec.subsections.get(i) {
                            walk_sec(sub, emit);
                        }
                    }
                }
            }
        }
    }

    for sec in &canonical.sections {
        walk_sec(sec, &mut push_block);
    }

    for tbl in &canonical.tables {
        let cap = match (&tbl.label, &tbl.caption) {
            (Some(l), Some(c)) => format!("{l}: {c}"),
            (Some(l), None) => l.clone(),
            (None, Some(c)) => c.clone(),
            (None, None) => tbl.id.clone(),
        };
        push_block("table_title", &cap, 0.03);
        let html_str = tbl
            .raw_html
            .clone()
            .unwrap_or_else(|| render_canonical_table_html(tbl));
        push_block("table", &html_str, 0.18);
    }

    for fig in &canonical.figures {
        let cap = match (&fig.label, &fig.caption) {
            (Some(l), Some(c)) => format!("{l}: {c}"),
            (Some(l), None) => l.clone(),
            (None, Some(c)) => c.clone(),
            (None, None) => fig.id.clone(),
        };
        push_block("figure_title", &cap, 0.04);
    }

    for r in &canonical.references {
        push_block("reference_content", &r.text, 0.03);
    }

    let mut out = String::new();
    for row in rows {
        if let Ok(line) = serde_json::to_string(&row) {
            out.push_str(&line);
            out.push('\n');
        }
    }
    out
}

/// Render an Obsidian Web Clipper compatible YAML-frontmatter Markdown document
/// (`render_clipper_markdown` <-> [`parse_clipper_markdown`] symmetric I/O).
pub fn render_clipper_markdown(canonical: &CanonicalFulltext, source_url: Option<&str>) -> String {
    let mut out = String::with_capacity(8192);
    out.push_str("---\n");
    let _ = writeln!(out, "schema: {}", canonical.schema);
    let _ = writeln!(out, "title: {}", yaml_quote(&canonical.title));
    if let Some(url) = source_url.filter(|u| !u.trim().is_empty()) {
        let _ = writeln!(out, "source: {}", yaml_quote(url));
    } else if let Some(doi) = &canonical.doi {
        let _ = writeln!(
            out,
            "source: {}",
            yaml_quote(&format!("https://doi.org/{doi}"))
        );
    }
    if let Some(doi) = &canonical.doi {
        let _ = writeln!(out, "doi: {}", yaml_quote(doi));
    }
    if let Some(pmid) = &canonical.pmid {
        let _ = writeln!(out, "pmid: {}", yaml_quote(pmid));
    }
    if let Some(pmcid) = &canonical.pmcid {
        let _ = writeln!(out, "pmcid: {}", yaml_quote(pmcid));
    }
    if let Some(arxiv) = &canonical.arxiv_id {
        let _ = writeln!(out, "arxiv_id: {}", yaml_quote(arxiv));
    }
    if !canonical.authors.is_empty() {
        out.push_str("authors:\n");
        for a in &canonical.authors {
            let _ = writeln!(out, "  - {}", yaml_quote(&a.name));
        }
    }
    if let Some(journal) = &canonical.journal {
        let _ = writeln!(out, "journal: {}", yaml_quote(journal));
    }
    if let Some(year) = canonical.year {
        let _ = writeln!(out, "published: {year}");
    }
    if !canonical.keywords.is_empty() {
        out.push_str("tags:\n");
        for k in &canonical.keywords {
            let _ = writeln!(out, "  - {}", yaml_quote(k));
        }
    }
    let _ = writeln!(
        out,
        "source_format: {}",
        format_as_str(canonical.source_format)
    );
    let _ = writeln!(
        out,
        "provenance: {}",
        yaml_quote(&canonical.provenance_note)
    );
    out.push_str("---\n\n");

    out.push_str(&render_markdown(canonical));
    out
}

/// Parse an Obsidian Web Clipper YAML-frontmatter Markdown note (or clean GFM
/// `fulltext.md`) symmetrically back into [`CanonicalFulltext`] so PaperForge
/// (`blocks.raw.jsonl` / RAG chunker) and Journal PDF synthesis work uniformly.
pub fn parse_clipper_markdown(md: &str, expected: Option<&PaperRef>) -> Result<CanonicalFulltext> {
    let trimmed = md.trim_start_matches('\u{feff}');
    let (fm, body) = split_yaml_frontmatter(trimmed);

    let mut title = fm.scalar("title");
    let doi = fm
        .scalar("doi")
        .and_then(|d| normalize_doi_candidate(&d))
        .or_else(|| expected.and_then(|p| p.doi.clone()))
        .map(|s| s.to_ascii_lowercase());
    let pmid = fm
        .scalar("pmid")
        .or_else(|| expected.and_then(|p| p.pmid.clone()));
    let pmcid = fm
        .scalar("pmcid")
        .or_else(|| expected.and_then(|p| p.pmcid.clone()));
    let arxiv_id = fm
        .scalar("arxiv_id")
        .or_else(|| expected.and_then(|p| p.arxiv_id.clone()));
    let journal = fm.scalar("journal");
    let year = fm
        .scalar("published")
        .or_else(|| fm.scalar("year"))
        .and_then(|s| extract_year_from_str(&s))
        .or_else(|| expected.and_then(|p| p.year));
    let authors: Vec<CanonicalAuthor> = fm
        .list("authors")
        .into_iter()
        .map(|name| CanonicalAuthor {
            name,
            affiliation: None,
            orcid: None,
        })
        .collect();
    let keywords = fm.list("tags");
    let source_format = match fm.scalar("source_format").as_deref() {
        Some("jats_xml") => Format::JatsXml,
        Some("pdf") => Format::Pdf,
        _ => Format::Html,
    };

    let mut abstract_parts: Vec<String> = Vec::new();
    let mut sections: Vec<CanonicalSection> = Vec::new();
    let mut stack: Vec<CanonicalSection> = Vec::new();
    let mut tables: Vec<CanonicalTable> = Vec::new();
    let mut figures: Vec<CanonicalFigure> = Vec::new();
    let mut references: Vec<CanonicalReference> = Vec::new();
    let mut sec_seq = 0usize;
    let mut para_seq = 0usize;

    enum Mode {
        Normal,
        Abstract,
        Tables,
        Figures,
        References,
    }
    let mut mode = Mode::Normal;

    let flush_to =
        |level: u8, stack: &mut Vec<CanonicalSection>, out: &mut Vec<CanonicalSection>| {
            while let Some(top) = stack.last() {
                if top.level < level {
                    break;
                }
                let popped = stack.pop().unwrap();
                if let Some(parent) = stack.last_mut() {
                    parent.subsections.push(popped);
                } else {
                    out.push(popped);
                }
            }
        };

    let lines: Vec<&str> = body.lines().collect();
    let mut i = 0usize;
    let mut para_buf: Vec<String> = Vec::new();

    let flush_para = |buf: &mut Vec<String>,
                      mode: &Mode,
                      abstract_parts: &mut Vec<String>,
                      stack: &mut Vec<CanonicalSection>,
                      sections: &mut Vec<CanonicalSection>,
                      para_seq: &mut usize| {
        if buf.is_empty() {
            return;
        }
        let text = collapse_ws(&buf.join(" "));
        buf.clear();
        if text.is_empty() {
            return;
        }
        match mode {
            Mode::Abstract => abstract_parts.push(text),
            Mode::Normal => {
                *para_seq += 1;
                let para = CanonicalParagraph {
                    id: format!("p_{:03}", *para_seq),
                    text,
                    source_locator: Some("clipper_md".into()),
                };
                if let Some(top) = stack.last_mut() {
                    top.paragraphs.push(para);
                } else {
                    if sections.is_empty() {
                        sections.push(CanonicalSection {
                            id: "sec_0".into(),
                            level: 1,
                            heading: "Introduction".into(),
                            sec_type: Some("intro".into()),
                            paragraphs: Vec::new(),
                            subsections: Vec::new(),
                            content_order: Vec::new(),
                        });
                    }
                    if let Some(first) = sections.last_mut() {
                        first.paragraphs.push(para);
                    }
                }
            }
            Mode::Tables | Mode::Figures | Mode::References => {}
        }
    };

    while i < lines.len() {
        let line = lines[i].trim_end();
        let tr = line.trim();

        if tr.is_empty() {
            flush_para(
                &mut para_buf,
                &mode,
                &mut abstract_parts,
                &mut stack,
                &mut sections,
                &mut para_seq,
            );
            i += 1;
            continue;
        }

        // Heading (# .. ######)
        let hash_count = tr.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hash_count) && tr.as_bytes().get(hash_count) == Some(&b' ') {
            flush_para(
                &mut para_buf,
                &mode,
                &mut abstract_parts,
                &mut stack,
                &mut sections,
                &mut para_seq,
            );
            let heading = tr[hash_count + 1..].trim().to_string();
            if hash_count == 1 && title.is_none() && !heading.is_empty() {
                title = Some(heading);
                i += 1;
                continue;
            }
            let lower_h = heading.to_ascii_lowercase();
            if hash_count == 2 && lower_h == "abstract" {
                flush_to(0, &mut stack, &mut sections);
                mode = Mode::Abstract;
                i += 1;
                continue;
            }
            if hash_count == 2 && lower_h == "tables" {
                flush_to(0, &mut stack, &mut sections);
                mode = Mode::Tables;
                i += 1;
                continue;
            }
            if hash_count == 2 && lower_h == "figures" {
                flush_to(0, &mut stack, &mut sections);
                mode = Mode::Figures;
                i += 1;
                continue;
            }
            if hash_count == 2 && lower_h == "references" {
                flush_to(0, &mut stack, &mut sections);
                mode = Mode::References;
                i += 1;
                continue;
            }
            if matches!(mode, Mode::Tables) && hash_count >= 3 {
                // Table caption heading `### Table 1: ...`
                let (lbl, cap) = match heading.split_once(':') {
                    Some((l, c)) => (Some(l.trim().to_string()), Some(c.trim().to_string())),
                    None => (Some(heading), None),
                };
                tables.push(CanonicalTable {
                    id: format!("tbl_{}", tables.len() + 1),
                    label: lbl,
                    caption: cap,
                    headers: Vec::new(),
                    rows: Vec::new(),
                    raw_html: None,
                });
                i += 1;
                continue;
            }
            mode = Mode::Normal;
            let level = (hash_count as u8).saturating_sub(1).max(1);
            flush_to(level, &mut stack, &mut sections);
            sec_seq += 1;
            stack.push(CanonicalSection {
                id: format!("sec_{sec_seq}"),
                level,
                heading: heading.clone(),
                sec_type: classify_heading_type(&heading),
                paragraphs: Vec::new(),
                subsections: Vec::new(),
                content_order: Vec::new(),
            });
            i += 1;
            continue;
        }

        // Obsidian callout `> [!abstract]`
        if tr.to_ascii_lowercase().starts_with("> [!abstract]") {
            flush_para(
                &mut para_buf,
                &mode,
                &mut abstract_parts,
                &mut stack,
                &mut sections,
                &mut para_seq,
            );
            mode = Mode::Abstract;
            i += 1;
            continue;
        }
        if matches!(mode, Mode::Abstract) && tr.starts_with('>') {
            let content = tr.trim_start_matches('>').trim();
            if !content.is_empty() {
                para_buf.push(content.to_string());
            }
            i += 1;
            continue;
        }

        // Skip top metadata bullet list emitted by `render_markdown` (`- **Authors:** ...`)
        if stack.is_empty()
            && sections.is_empty()
            && matches!(mode, Mode::Normal)
            && (tr.starts_with("- **Authors:**")
                || tr.starts_with("- **Journal:**")
                || tr.starts_with("- **Year:**")
                || tr.starts_with("- **DOI:**")
                || tr.starts_with("- **PMCID:**")
                || tr.starts_with("- **PMID:**")
                || tr.starts_with("- **Source Provenance:**")
                || tr.starts_with("**Keywords:**"))
        {
            i += 1;
            continue;
        }

        // GFM table block (`| ... |`)
        if tr.starts_with('|') && tr.ends_with('|') {
            flush_para(
                &mut para_buf,
                &mode,
                &mut abstract_parts,
                &mut stack,
                &mut sections,
                &mut para_seq,
            );
            let mut tbl_lines = Vec::new();
            while i < lines.len() {
                let row_t = lines[i].trim();
                if row_t.starts_with('|') && row_t.ends_with('|') {
                    tbl_lines.push(row_t);
                    i += 1;
                } else {
                    break;
                }
            }
            if let Some(parsed_tbl) = parse_gfm_table(&tbl_lines) {
                if matches!(mode, Mode::Tables) {
                    if let Some(last) = tables.last_mut() {
                        if last.headers.is_empty() && last.rows.is_empty() {
                            last.headers = parsed_tbl.headers;
                            last.rows = parsed_tbl.rows;
                            last.raw_html = Some(render_canonical_table_html(last));
                            continue;
                        }
                    }
                }
                let seq = tables.len() + 1;
                let mut t = CanonicalTable {
                    id: format!("tbl_{seq}"),
                    label: Some(format!("Table {seq}")),
                    caption: None,
                    headers: parsed_tbl.headers,
                    rows: parsed_tbl.rows,
                    raw_html: None,
                };
                t.raw_html = Some(render_canonical_table_html(&t));
                tables.push(t);
            }
            continue;
        }

        match mode {
            Mode::Figures => {
                if let Some(rest) = tr.strip_prefix("- ").or_else(|| tr.strip_prefix("* ")) {
                    let clean = rest.replace("**", "");
                    let (lbl, cap) = match clean.split_once(':') {
                        Some((l, c)) => (Some(l.trim().to_string()), Some(c.trim().to_string())),
                        None => (Some(format!("Figure {}", figures.len() + 1)), Some(clean)),
                    };
                    figures.push(CanonicalFigure {
                        id: format!("fig_{}", figures.len() + 1),
                        label: lbl,
                        caption: cap,
                        graphic_href: None,
                    });
                }
            }
            Mode::References => {
                let clean = tr.trim_start_matches("- ").trim_start_matches("* ").trim();
                let (num, text) = split_leading_ref_number(clean);
                if !text.is_empty() {
                    let r_doi = extract_doi_from_text(&text);
                    let r_year = extract_year_from_str(&text).map(|y| y.to_string());
                    references.push(CanonicalReference {
                        id: format!("ref_{}", references.len() + 1),
                        citation_number: num,
                        text,
                        doi: r_doi,
                        pmid: None,
                        year: r_year,
                    });
                }
            }
            Mode::Tables => {}
            Mode::Normal | Mode::Abstract => {
                para_buf.push(tr.to_string());
            }
        }
        i += 1;
    }

    flush_para(
        &mut para_buf,
        &mode,
        &mut abstract_parts,
        &mut stack,
        &mut sections,
        &mut para_seq,
    );
    flush_to(0, &mut stack, &mut sections);

    let resolved_title = title
        .filter(|s| !s.trim().is_empty())
        .or_else(|| expected.and_then(|p| p.title.clone()))
        .unwrap_or_else(|| fallback_title(expected));
    let abstract_text = (!abstract_parts.is_empty()).then(|| abstract_parts.join("\n\n"));
    let provenance_note = fm
        .scalar("provenance")
        .unwrap_or_else(|| build_provenance_note(source_format, doi.as_deref(), pmcid.as_deref()));

    if sections.is_empty()
        && abstract_text.is_none()
        && resolved_title == "Untitled Research Article"
    {
        return Err(FetchError::InvalidInput(
            "Markdown input contained no recognizable title, abstract, or sections".into(),
        ));
    }

    Ok(CanonicalFulltext {
        schema: CANONICAL_FULLTEXT_SCHEMA.into(),
        source_format,
        source_sha256: Some(sha256_hex(md.as_bytes())),
        doi,
        pmid,
        pmcid,
        arxiv_id,
        title: resolved_title,
        authors,
        journal,
        year,
        abstract_text,
        keywords,
        sections,
        tables,
        figures,
        references,
        provenance_note,
    })
}

/// Render flagship journal-grade (Lancet / NEJM / Nature Medicine style),
/// self-contained print-ready HTML suitable for headless Chromium
/// `Page.printToPDF` (Tier A PDF synthesis) or browser preview.
pub fn render_printable_html(canonical: &CanonicalFulltext) -> String {
    let mut out = String::with_capacity(20480);
    let journal_head = canonical
        .journal
        .as_deref()
        .unwrap_or("CLINICAL & TRANSLATIONAL RESEARCH");
    let running_doi = canonical.doi.as_deref().unwrap_or("");
    let edition_badge = match canonical.source_format {
        Format::JatsXml => "ORIGINAL ARTICLE  ·  JATS XML EDITION",
        Format::Html => "ORIGINAL ARTICLE  ·  PUBLISHER HTML EDITION",
        Format::Pdf => "ORIGINAL ARTICLE  ·  DIGITAL EDITION",
    };
    let _ = writeln!(
        out,
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>{}</title>",
        escape_html(&canonical.title)
    );
    out.push_str(
        "<style>\
        @page{size:letter;margin:16mm 15mm 17mm 15mm;}\
        *{box-sizing:border-box;}\
        body{font-family:Georgia,'Times New Roman',serif;font-size:9.3pt;line-height:1.45;color:#0f172a;max-width:740px;margin:0 auto;}\
        .masthead{display:flex;justify-content:space-between;align-items:baseline;border-top:2.5pt solid #0f3a5c;border-bottom:0.75pt solid #cbd5e1;padding:5.5pt 0 4.5pt 0;margin-bottom:9pt;font-family:'Helvetica Neue',Arial,sans-serif;}\
        .masthead-left{display:flex;align-items:baseline;gap:8pt;flex-wrap:wrap;}\
        .masthead .journal{font-size:8.6pt;font-weight:700;letter-spacing:0.08em;text-transform:uppercase;color:#0f3a5c;font-family:Georgia,'Times New Roman',serif;}\
        .masthead .badge{font-size:6.8pt;font-weight:700;letter-spacing:0.07em;text-transform:uppercase;color:#8c1d40;border:0.6pt solid #8c1d40;padding:1pt 4.5pt;border-radius:1.5pt;}\
        .masthead .ribbon{font-size:7.6pt;color:#475569;font-variant-numeric:tabular-nums;}\
        h1{font-family:Georgia,'Times New Roman',serif;font-size:18pt;line-height:1.18;font-weight:700;margin:0 0 6pt 0;color:#0b192c;letter-spacing:-0.01em;}\
        .authors{font-family:'Helvetica Neue',Arial,sans-serif;font-size:9.5pt;font-weight:600;color:#1e293b;margin-bottom:2.5pt;}\
        .affiliations{font-family:'Helvetica Neue',Arial,sans-serif;font-size:7.9pt;font-style:italic;color:#475569;margin-bottom:6pt;line-height:1.3;}\
        .meta-bar{font-family:'Helvetica Neue',Arial,sans-serif;font-size:7.9pt;color:#334155;border-top:0.5pt solid #e2e8f0;border-bottom:0.5pt solid #cbd5e1;padding:4pt 0;margin-bottom:10pt;font-variant-numeric:tabular-nums;}\
        .abstract-box{background:#f6f8fb;border-top:1.5pt solid #0f3a5c;border-bottom:0.75pt solid #cbd5e1;border-left:2.5pt solid #0f3a5c;padding:8pt 11pt;margin:0 0 12pt 0;}\
        .abstract-label{font-family:'Helvetica Neue',Arial,sans-serif;font-size:8pt;font-weight:700;text-transform:uppercase;letter-spacing:0.09em;color:#0f3a5c;margin-bottom:4pt;}\
        .abstract-box p{margin:0;text-align:justify;font-size:9.1pt;line-height:1.42;}\
        .keywords{font-family:'Helvetica Neue',Arial,sans-serif;font-size:7.9pt;color:#475569;margin-top:5pt;padding-top:4pt;border-top:0.4pt solid #e2e8f0;}\
        .article-columns{column-count:2;column-gap:18pt;text-align:justify;hyphens:auto;}\
        .article-columns h2{font-family:'Helvetica Neue',Arial,sans-serif;font-size:10.1pt;font-weight:700;color:#0f3a5c;margin:11pt 0 4.5pt 0;border-bottom:0.6pt solid #cbd5e1;padding-bottom:2pt;break-after:avoid;page-break-after:avoid;text-align:left;}\
        .article-columns h3,.article-columns h4,.article-columns h5,.article-columns h6{font-family:'Helvetica Neue',Arial,sans-serif;font-size:9.2pt;font-weight:700;color:#1e293b;margin:8pt 0 3pt 0;break-after:avoid;page-break-after:avoid;text-align:left;}\
        .article-columns p{margin:0 0 5.5pt 0;orphans:3;widows:3;}\
        .article-columns p.lead-para::first-letter{float:left;font-size:26pt;line-height:0.84;padding:2pt 5pt 0 0;font-weight:700;color:#0f3a5c;font-family:Georgia,'Times New Roman',serif;}\
        .table-block{column-span:all;break-inside:avoid;page-break-inside:avoid;margin:9pt 0 11pt 0;}\
        .caption{font-family:'Helvetica Neue',Arial,sans-serif;font-weight:400;font-size:8.3pt;color:#1e293b;margin-bottom:4pt;text-align:left;}\
        .caption strong{color:#0f3a5c;font-weight:700;}\
        table{border-collapse:collapse;width:100%;font-family:'Helvetica Neue',Arial,sans-serif;font-size:8pt;font-variant-numeric:tabular-nums;border-top:1.5pt solid #0f3a5c;border-bottom:1.5pt solid #0f3a5c;}\
        th,td{padding:4pt 6pt;text-align:left;vertical-align:top;border-bottom:0.4pt solid #e2e8f0;}\
        th{background:#eef2f6;font-weight:700;border-bottom:0.75pt solid #0f3a5c;color:#0f172a;}\
        .fig-box{border:0.6pt solid #cbd5e1;border-left:2pt solid #0f3a5c;background:#f8fafc;padding:6.5pt 9pt;margin:7pt 0;font-family:'Helvetica Neue',Arial,sans-serif;font-size:8.2pt;break-inside:avoid;page-break-inside:avoid;text-align:left;}\
        .fig-box strong{color:#0f3a5c;}\
        ol.refs{font-size:7.8pt;line-height:1.34;padding-left:15pt;color:#334155;margin:4pt 0;text-align:left;}\
        ol.refs li{margin-bottom:2.8pt;}\
        .colophon{column-span:all;font-family:'Helvetica Neue',Arial,sans-serif;font-size:7.3pt;color:#64748b;border-top:0.5pt solid #cbd5e1;padding-top:5pt;margin-top:12pt;text-align:left;}\
        </style></head>",
    );
    let _ = writeln!(
        out,
        "<body data-journal=\"{}\" data-doi=\"{}\">",
        escape_html(journal_head),
        escape_html(running_doi)
    );
    let mut ribbon_parts = Vec::new();
    if let Some(y) = canonical.year {
        ribbon_parts.push(y.to_string());
    }
    if let Some(doi) = &canonical.doi {
        ribbon_parts.push(format!("https://doi.org/{doi}"));
    }
    let _ = writeln!(
        out,
        "<div class=\"masthead\"><div class=\"masthead-left\"><span class=\"journal\">{}</span><span class=\"badge\">{}</span></div><span class=\"ribbon\">{}</span></div>",
        escape_html(journal_head),
        escape_html(edition_badge),
        escape_html(&ribbon_parts.join("  ·  "))
    );
    let _ = writeln!(out, "<h1>{}</h1>", escape_html(&canonical.title));
    if !canonical.authors.is_empty() {
        let names = canonical
            .authors
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(out, "<div class=\"authors\">{}</div>", escape_html(&names));
        let affs: Vec<&str> = canonical
            .authors
            .iter()
            .filter_map(|a| a.affiliation.as_deref())
            .collect();
        if !affs.is_empty() {
            let _ = writeln!(
                out,
                "<div class=\"affiliations\">{}</div>",
                escape_html(&affs.join("; "))
            );
        }
    }
    let mut meta_items = Vec::new();
    if let Some(j) = &canonical.journal {
        meta_items.push(format!("<strong>Journal:</strong> {}", escape_html(j)));
    }
    if let Some(y) = canonical.year {
        meta_items.push(format!("<strong>Published:</strong> {y}"));
    }
    if let Some(doi) = &canonical.doi {
        meta_items.push(format!("<strong>DOI:</strong> {}", escape_html(doi)));
    }
    if let Some(pmcid) = &canonical.pmcid {
        meta_items.push(format!("<strong>PMCID:</strong> {}", escape_html(pmcid)));
    }
    if let Some(pmid) = &canonical.pmid {
        meta_items.push(format!("<strong>PMID:</strong> {}", escape_html(pmid)));
    }
    if !meta_items.is_empty() {
        let _ = writeln!(
            out,
            "<div class=\"meta-bar\">{}</div>",
            meta_items.join(" &nbsp;·&nbsp; ")
        );
    }

    if canonical.abstract_text.is_some() || !canonical.keywords.is_empty() {
        out.push_str("<div class=\"abstract-box\"><div class=\"abstract-label\">Abstract</div>");
        if let Some(abs) = &canonical.abstract_text {
            let _ = writeln!(out, "<p>{}</p>", escape_html(abs));
        }
        if !canonical.keywords.is_empty() {
            let _ = writeln!(
                out,
                "<div class=\"keywords\"><strong>Keywords:</strong> {}</div>",
                escape_html(&canonical.keywords.join("; "))
            );
        }
        out.push_str("</div>");
    }

    out.push_str("<div class=\"article-columns\">");
    let mut lead_marked = false;
    for (idx, sec) in canonical.sections.iter().enumerate() {
        render_html_numbered_section_editorial(
            &mut out,
            sec,
            &format!("{}", idx + 1),
            &mut lead_marked,
        );
    }

    for tbl in &canonical.tables {
        let label = tbl.label.as_deref().unwrap_or(&tbl.id);
        let cap = tbl.caption.as_deref().unwrap_or("");
        out.push_str("<div class=\"table-block\">");
        let _ = writeln!(
            out,
            "<div class=\"caption\"><strong>{}.</strong> {}</div>",
            escape_html(label),
            escape_html(cap)
        );
        out.push_str(&render_canonical_table_html(tbl));
        out.push_str("</div>");
    }

    if !canonical.figures.is_empty() {
        out.push_str("<h2>Figures</h2>");
        for fig in &canonical.figures {
            let label = fig.label.as_deref().unwrap_or(&fig.id);
            let cap = fig.caption.as_deref().unwrap_or("");
            let _ = write!(
                out,
                "<div class=\"fig-box\"><strong>{}.</strong> {}",
                escape_html(label),
                escape_html(cap)
            );
            if let Some(href) = fig
                .graphic_href
                .as_deref()
                .filter(|href| safe_figure_href(href))
            {
                let _ = write!(
                    out,
                    "<img src=\"{}\" alt=\"{}\">",
                    escape_html(href),
                    escape_html(cap)
                );
            }
            out.push_str("</div>");
        }
    }

    if !canonical.references.is_empty() {
        out.push_str("<h2>References</h2><ol class=\"refs\">");
        for r in &canonical.references {
            let _ = writeln!(out, "<li>{}</li>", escape_html(&r.text));
        }
        out.push_str("</ol>");
    }

    let _ = writeln!(
        out,
        "<div class=\"colophon\">{}</div>",
        escape_html(&canonical.provenance_note)
    );
    out.push_str("</div></body></html>");
    out
}

// ---------------------------------------------------------------------------
// Searchable PDF Synthesis (Pure-Rust lopdf + Optional Browser PrintToPDF)
// ---------------------------------------------------------------------------

/// Live on-demand journal-typeset PDF rendering result (in-memory bytes,
/// SHA-256, suggested filename, engine, and verification status).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RenderedJournalPdf {
    pub bytes: Vec<u8>,
    pub sha256: String,
    pub filename: String,
    pub engine: PdfSynthEngine,
    pub verification: Verification,
}

/// Synthesize a flagship journal-grade (Lancet / NEJM / Nature Medicine style),
/// multi-page, 100% text-selectable & editable vector PDF directly from
/// [`CanonicalFulltext`] using pure-Rust `lopdf` (zero browser dependency).
///
/// Layout:
/// - Page 1 full-width masthead (`2.2pt` navy top rule, uppercase journal name,
///   `ORIGINAL ARTICLE` badge, year/DOI), bold `16.5pt` serif title, authors,
///   affiliations, hairline metadata bar, and ONE continuous shaded Abstract box
///   with `2.5pt` navy left accent bar (zero per-line zebra gaps).
/// - True two-column editorial body (`252pt` columns + `16pt` gutter), numbered
///   navy section headers with widow/orphan guard, real Booktabs-style grid tables
///   (no raw `"|"` pipes), shaded figure frames, hanging-indent `7.8pt` references,
///   running headers (pages 2+), and discreet colophon footer (`Page N of M`).
pub fn synthesize_pdf_from_canonical(canonical: &CanonicalFulltext) -> Result<Vec<u8>> {
    const PAGE_W: f32 = 612.0;
    const PAGE_H: f32 = 792.0;
    const MARGIN_X: f32 = 46.0;
    const MARGIN_TOP: f32 = 54.0;
    const MARGIN_BOTTOM: f32 = 48.0;
    const FULL_W: f32 = PAGE_W - 2.0 * MARGIN_X; // 520.0 pt
    const COL_GAP: f32 = 16.0;
    const COL_W: f32 = (FULL_W - COL_GAP) / 2.0; // 252.0 pt
    const COL_X: [f32; 2] = [MARGIN_X, MARGIN_X + COL_W + COL_GAP];

    #[derive(Clone, Copy)]
    enum FontRole {
        Regular,
        Bold,
        Italic,
        Serif,
        SerifBold,
    }

    impl FontRole {
        fn pdf_name(self) -> &'static str {
            match self {
                Self::Regular => "F1",
                Self::Bold => "F2",
                Self::Italic => "F4",
                Self::Serif => "F5",
                Self::SerifBold => "F6",
            }
        }
        fn is_bold(self) -> bool {
            matches!(self, Self::Bold | Self::SerifBold)
        }
        fn is_mono(self) -> bool {
            false
        }
    }

    struct WrappedLine {
        font: FontRole,
        size: f32,
        leading: f32,
        text: String,
        rgb: (f32, f32, f32),
        indent: f32,
    }

    let wrap_for_pts = |text: &str,
                        font: FontRole,
                        size: f32,
                        leading: f32,
                        max_pts: f32,
                        rgb: (f32, f32, f32),
                        indent: f32|
     -> Vec<WrappedLine> {
        let safe = sanitize_pdf_winansi(text);
        wrap_words_by_pts(
            &safe,
            max_pts.max(72.0),
            size,
            font.is_bold(),
            font.is_mono(),
        )
        .into_iter()
        .map(|w| WrappedLine {
            font,
            size,
            leading,
            text: w,
            rgb,
            indent,
        })
        .collect()
    };

    let mut pages_streams: Vec<Vec<u8>> = Vec::new();
    let mut cur = String::with_capacity(8192);
    let mut y = PAGE_H - MARGIN_TOP;

    // 1. Page 1 Full-Width Editorial Masthead
    let navy = (0.059f32, 0.227f32, 0.361f32);
    let crimson = (0.549f32, 0.114f32, 0.251f32);
    let ink = (0.043f32, 0.098f32, 0.173f32);
    let slate = (0.278f32, 0.333f32, 0.412f32);

    let top_rule_y = y + 12.0;
    let _ = writeln!(
        cur,
        "q 2.2 w {:.3} {:.3} {:.3} RG {MARGIN_X:.1} {top_rule_y:.1} m {:.1} {top_rule_y:.1} l S Q",
        navy.0,
        navy.1,
        navy.2,
        PAGE_W - MARGIN_X
    );
    let mut right_meta = Vec::new();
    if let Some(yr) = canonical.year {
        right_meta.push(yr.to_string());
    }
    if let Some(doi) = &canonical.doi {
        right_meta.push(format!("DOI: {doi}"));
    }
    let rm = if !right_meta.is_empty() {
        Some(sanitize_pdf_winansi(&right_meta.join("  |  ")))
    } else {
        None
    };
    let rm_w = rm
        .as_deref()
        .map(|s| estimate_pdf_text_width(s, 7.6, false, false))
        .unwrap_or(0.0);
    let badge_text = "ORIGINAL ARTICLE";
    let sep_text = " \u{00B7} ";
    let sep_w = estimate_pdf_text_width(sep_text, 8.5, true, false);
    let badge_w = estimate_pdf_text_width(badge_text, 6.8, true, false);
    let journal_label = sanitize_pdf_winansi(
        canonical
            .journal
            .as_deref()
            .unwrap_or("CLINICAL & TRANSLATIONAL RESEARCH"),
    )
    .to_uppercase();
    let max_journal_w = (FULL_W - rm_w - badge_w - sep_w - 28.0).max(160.0);
    let journal_short = fit_pdf_text_boundary(&journal_label, max_journal_w, 8.5, true);
    let j_w = estimate_pdf_text_width(&journal_short, 8.5, true, false);
    let _ = writeln!(
        cur,
        "BT {:.3} {:.3} {:.3} rg /F2 8.5 Tf 1 0 0 1 {MARGIN_X:.1} {y:.1} Tm ({}) Tj ET",
        navy.0,
        navy.1,
        navy.2,
        escape_pdf_literal(&journal_short)
    );
    let sep_x = MARGIN_X + j_w + 4.0;
    let badge_x = sep_x + sep_w + 4.0;
    let right_limit = if rm.is_some() {
        PAGE_W - MARGIN_X - rm_w - 10.0
    } else {
        PAGE_W - MARGIN_X
    };
    if badge_x + badge_w <= right_limit {
        let _ = writeln!(
            cur,
            "BT {:.3} {:.3} {:.3} rg /F2 8.5 Tf 1 0 0 1 {sep_x:.1} {y:.1} Tm ( \\267 ) Tj ET",
            slate.0, slate.1, slate.2,
        );
        let _ = writeln!(
            cur,
            "BT {:.3} {:.3} {:.3} rg /F2 6.8 Tf 1 0 0 1 {badge_x:.1} {:.1} Tm ({badge_text}) Tj ET",
            crimson.0,
            crimson.1,
            crimson.2,
            y + 0.5
        );
    }
    if let Some(rm) = rm {
        let rx = (PAGE_W - MARGIN_X - rm_w).max(badge_x + badge_w + 8.0);
        let _ = writeln!(
            cur,
            "BT {:.3} {:.3} {:.3} rg /F1 7.6 Tf 1 0 0 1 {rx:.1} {y:.1} Tm ({}) Tj ET",
            slate.0,
            slate.1,
            slate.2,
            escape_pdf_literal(&rm)
        );
    }
    y -= 6.5;
    let _ = writeln!(
        cur,
        "q 0.65 w 0.796 0.835 0.882 RG {MARGIN_X:.1} {y:.1} m {:.1} {y:.1} l S Q",
        PAGE_W - MARGIN_X
    );
    y -= 17.0;

    // Title
    for line in wrap_for_pts(
        &canonical.title,
        FontRole::SerifBold,
        16.5,
        20.5,
        FULL_W,
        ink,
        0.0,
    ) {
        let _ = writeln!(
            cur,
            "BT {:.3} {:.3} {:.3} rg /{} {:.1} Tf 1 0 0 1 {MARGIN_X:.1} {y:.1} Tm ({}) Tj ET",
            line.rgb.0,
            line.rgb.1,
            line.rgb.2,
            line.font.pdf_name(),
            line.size,
            escape_pdf_literal(&line.text)
        );
        y -= line.leading;
    }
    y -= 2.0;

    // Authors & affiliations
    if !canonical.authors.is_empty() {
        let auth = canonical
            .authors
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        for line in wrap_for_pts(
            &auth,
            FontRole::Bold,
            9.2,
            12.8,
            FULL_W,
            (0.118, 0.161, 0.231),
            0.0,
        ) {
            let _ = writeln!(
                cur,
                "BT {:.3} {:.3} {:.3} rg /{} {:.1} Tf 1 0 0 1 {MARGIN_X:.1} {y:.1} Tm ({}) Tj ET",
                line.rgb.0,
                line.rgb.1,
                line.rgb.2,
                line.font.pdf_name(),
                line.size,
                escape_pdf_literal(&line.text)
            );
            y -= line.leading;
        }
        let affs: Vec<&str> = canonical
            .authors
            .iter()
            .filter_map(|a| a.affiliation.as_deref())
            .collect();
        if !affs.is_empty() {
            for line in wrap_for_pts(
                &affs.join("; "),
                FontRole::Italic,
                7.8,
                10.6,
                FULL_W,
                slate,
                0.0,
            ) {
                let _ = writeln!(
                    cur,
                    "BT {:.3} {:.3} {:.3} rg /{} {:.1} Tf 1 0 0 1 {MARGIN_X:.1} {y:.1} Tm ({}) Tj ET",
                    line.rgb.0,
                    line.rgb.1,
                    line.rgb.2,
                    line.font.pdf_name(),
                    line.size,
                    escape_pdf_literal(&line.text)
                );
                y -= line.leading;
            }
        }
    }

    let mut meta_parts = Vec::new();
    if let Some(j) = &canonical.journal {
        meta_parts.push(format!("Journal: {j}"));
    }
    if let Some(yr) = canonical.year {
        meta_parts.push(format!("Published: {yr}"));
    }
    if let Some(doi) = &canonical.doi {
        meta_parts.push(format!("DOI: {doi}"));
    }
    if let Some(pmcid) = &canonical.pmcid {
        meta_parts.push(format!("PMCID: {pmcid}"));
    }
    if let Some(pmid) = &canonical.pmid {
        meta_parts.push(format!("PMID: {pmid}"));
    }
    if !meta_parts.is_empty() {
        y -= 2.0;
        let _ = writeln!(
            cur,
            "q 0.45 w 0.886 0.910 0.941 RG {MARGIN_X:.1} {:.1} m {:.1} {:.1} l S Q",
            y + 9.0,
            PAGE_W - MARGIN_X,
            y + 9.0
        );
        for line in wrap_for_pts(
            &meta_parts.join("  |  "),
            FontRole::Regular,
            7.8,
            11.0,
            FULL_W,
            slate,
            0.0,
        ) {
            let _ = writeln!(
                cur,
                "BT {:.3} {:.3} {:.3} rg /{} {:.1} Tf 1 0 0 1 {MARGIN_X:.1} {y:.1} Tm ({}) Tj ET",
                line.rgb.0,
                line.rgb.1,
                line.rgb.2,
                line.font.pdf_name(),
                line.size,
                escape_pdf_literal(&line.text)
            );
            y -= line.leading;
        }
        let _ = writeln!(
            cur,
            "q 0.6 w 0.796 0.835 0.882 RG {MARGIN_X:.1} {:.1} m {:.1} {:.1} l S Q",
            y + 6.5,
            PAGE_W - MARGIN_X,
            y + 6.5
        );
        y -= 4.0;
    }

    // 2. ONE Continuous Shaded Abstract Box (no per-line zebra gaps!)
    if canonical.abstract_text.is_some() || !canonical.keywords.is_empty() {
        let mut abs_lines: Vec<WrappedLine> = Vec::new();
        if let Some(abs) = &canonical.abstract_text {
            abs_lines.extend(wrap_for_pts(
                abs,
                FontRole::Serif,
                9.1,
                12.6,
                FULL_W - 22.0,
                ink,
                11.0,
            ));
        }
        if !canonical.keywords.is_empty() {
            abs_lines.extend(wrap_for_pts(
                &format!("Keywords: {}", canonical.keywords.join("; ")),
                FontRole::Italic,
                8.0,
                11.4,
                FULL_W - 22.0,
                slate,
                11.0,
            ));
        }
        let box_h = 8.0 + 13.5 + abs_lines.iter().map(|l| l.leading).sum::<f32>() + 5.0;
        if y - box_h < MARGIN_BOTTOM + 24.0 {
            pages_streams.push(std::mem::take(&mut cur).into_bytes());
            y = PAGE_H - MARGIN_TOP;
        }
        let box_top = y + 4.0;
        let box_bottom = box_top - box_h;
        let _ = writeln!(
            cur,
            "q 0.965 0.973 0.984 rg {MARGIN_X:.1} {box_bottom:.1} {FULL_W:.1} {box_h:.1} re f \
             {:.3} {:.3} {:.3} rg {MARGIN_X:.1} {box_bottom:.1} 2.6 {box_h:.1} re f \
             1.5 w {:.3} {:.3} {:.3} RG {MARGIN_X:.1} {box_top:.1} m {:.1} {box_top:.1} l S \
             0.65 w 0.796 0.835 0.882 RG {MARGIN_X:.1} {box_bottom:.1} m {:.1} {box_bottom:.1} l S Q",
            navy.0,
            navy.1,
            navy.2,
            navy.0,
            navy.1,
            navy.2,
            PAGE_W - MARGIN_X,
            PAGE_W - MARGIN_X
        );
        y -= 6.0;
        let _ = writeln!(
            cur,
            "BT {:.3} {:.3} {:.3} rg /F2 8.2 Tf 1 0 0 1 {:.1} {y:.1} Tm (ABSTRACT) Tj ET",
            navy.0,
            navy.1,
            navy.2,
            MARGIN_X + 11.0
        );
        y -= 13.5;
        for line in abs_lines {
            let _ = writeln!(
                cur,
                "BT {:.3} {:.3} {:.3} rg /{} {:.1} Tf 1 0 0 1 {:.1} {y:.1} Tm ({}) Tj ET",
                line.rgb.0,
                line.rgb.1,
                line.rgb.2,
                line.font.pdf_name(),
                line.size,
                MARGIN_X + line.indent,
                escape_pdf_literal(&line.text)
            );
            y -= line.leading;
        }
        y = box_bottom - 14.0;
    } else {
        y -= 6.0;
    }

    // 3. Two-Column Editorial Body Engine
    let mut col: usize = 0;
    let mut col_top_y: f32 = y;
    if col_top_y - 60.0 < MARGIN_BOTTOM {
        pages_streams.push(std::mem::take(&mut cur).into_bytes());
        col = 0;
        col_top_y = PAGE_H - MARGIN_TOP;
        y = col_top_y;
    }

    let next_col_or_page = |col: &mut usize,
                            y: &mut f32,
                            col_top_y: &mut f32,
                            pages_streams: &mut Vec<Vec<u8>>,
                            cur: &mut String,
                            needed_h: f32| {
        if *y - needed_h >= MARGIN_BOTTOM {
            return;
        }
        if *col == 0 {
            *col = 1;
            *y = *col_top_y;
        } else {
            pages_streams.push(std::mem::take(cur).into_bytes());
            *col = 0;
            *col_top_y = PAGE_H - MARGIN_TOP;
            *y = *col_top_y;
        }
    };

    enum BodyBlock {
        SectionHead { level: u8, title: String },
        Paragraph(String),
    }

    let mut body_blocks: Vec<BodyBlock> = Vec::new();
    fn collect_sec_blocks(sec: &CanonicalSection, prefix: &str, out: &mut Vec<BodyBlock>) {
        let heading = if starts_with_section_number(&sec.heading) {
            sec.heading.clone()
        } else {
            format!("{prefix}. {}", sec.heading)
        };
        out.push(BodyBlock::SectionHead {
            level: sec.level,
            title: heading,
        });
        if sec.content_order.is_empty() {
            for p in &sec.paragraphs {
                out.push(BodyBlock::Paragraph(p.text.clone()));
            }
            for (idx, sub) in sec.subsections.iter().enumerate() {
                collect_sec_blocks(sub, &format!("{prefix}.{}", idx + 1), out);
            }
        } else {
            for item in &sec.content_order {
                match *item {
                    SectionItem::Paragraph(i) => {
                        if let Some(p) = sec.paragraphs.get(i) {
                            out.push(BodyBlock::Paragraph(p.text.clone()));
                        }
                    }
                    SectionItem::Subsection(i) => {
                        if let Some(sub) = sec.subsections.get(i) {
                            collect_sec_blocks(sub, &format!("{prefix}.{}", i + 1), out);
                        }
                    }
                }
            }
        }
    }
    for (idx, sec) in canonical.sections.iter().enumerate() {
        collect_sec_blocks(sec, &format!("{}", idx + 1), &mut body_blocks);
    }

    for block in &body_blocks {
        match block {
            BodyBlock::SectionHead { level, title } => {
                let (size, leading, color) = match level {
                    1 => (10.1, 13.8, navy),
                    2 => (9.2, 12.6, ink),
                    _ => (8.8, 12.0, slate),
                };
                let wrapped = wrap_for_pts(title, FontRole::Bold, size, leading, COL_W, color, 0.0);
                let head_h = wrapped.iter().map(|l| l.leading).sum::<f32>();
                // Widow/orphan guard: keep heading with at least ~2 lines of following text
                next_col_or_page(
                    &mut col,
                    &mut y,
                    &mut col_top_y,
                    &mut pages_streams,
                    &mut cur,
                    head_h + 26.0,
                );
                if y < col_top_y - 1.0 {
                    y -= if *level == 1 { 5.0 } else { 3.0 };
                }
                for line in &wrapped {
                    let _ = writeln!(
                        cur,
                        "BT {:.3} {:.3} {:.3} rg /F2 {:.1} Tf 1 0 0 1 {:.1} {y:.1} Tm ({}) Tj ET",
                        line.rgb.0,
                        line.rgb.1,
                        line.rgb.2,
                        line.size,
                        COL_X[col],
                        escape_pdf_literal(&line.text)
                    );
                    y -= line.leading;
                }
                if *level == 1 {
                    let ry = y + 9.5;
                    let _ = writeln!(
                        cur,
                        "q 0.55 w 0.796 0.835 0.882 RG {:.1} {ry:.1} m {:.1} {ry:.1} l S Q",
                        COL_X[col],
                        COL_X[col] + COL_W
                    );
                    y -= 2.5;
                }
            }
            BodyBlock::Paragraph(text) => {
                let wrapped = wrap_for_pts(text, FontRole::Serif, 9.0, 12.2, COL_W, ink, 0.0);
                for line in wrapped {
                    next_col_or_page(
                        &mut col,
                        &mut y,
                        &mut col_top_y,
                        &mut pages_streams,
                        &mut cur,
                        line.leading,
                    );
                    let _ = writeln!(
                        cur,
                        "BT {:.3} {:.3} {:.3} rg /F5 {:.1} Tf 1 0 0 1 {:.1} {y:.1} Tm ({}) Tj ET",
                        line.rgb.0,
                        line.rgb.1,
                        line.rgb.2,
                        line.size,
                        COL_X[col],
                        escape_pdf_literal(&line.text)
                    );
                    y -= line.leading;
                }
                y -= 4.0;
            }
        }
    }

    // 4. Booktabs-Style Tables (real multi-column grid, no raw "|" pipes)
    if !canonical.tables.is_empty() {
        for tbl in &canonical.tables {
            let cap_prefix = tbl.label.as_deref().unwrap_or("Table");
            let cap_full = match &tbl.caption {
                Some(c) if !c.is_empty() => format!("{cap_prefix}. {c}"),
                _ => cap_prefix.to_string(),
            };
            let cols = tbl
                .headers
                .len()
                .max(tbl.rows.iter().map(|r| r.len()).max().unwrap_or(0));
            if cols == 0 {
                let cap_lines =
                    wrap_for_pts(&cap_full, FontRole::Bold, 8.6, 11.8, COL_W, navy, 0.0);
                for line in cap_lines {
                    next_col_or_page(
                        &mut col,
                        &mut y,
                        &mut col_top_y,
                        &mut pages_streams,
                        &mut cur,
                        line.leading,
                    );
                    let _ = writeln!(
                        cur,
                        "BT {:.3} {:.3} {:.3} rg /F2 8.6 Tf 1 0 0 1 {:.1} {y:.1} Tm ({}) Tj ET",
                        navy.0,
                        navy.1,
                        navy.2,
                        COL_X[col],
                        escape_pdf_literal(&line.text)
                    );
                    y -= line.leading;
                }
                continue;
            }

            // Span full page width (520pt) for crisp readable Booktabs tables
            if !(col == 0 && (y - col_top_y).abs() < 1.0) {
                pages_streams.push(std::mem::take(&mut cur).into_bytes());
                col_top_y = PAGE_H - MARGIN_TOP;
                y = col_top_y;
            }

            let mut max_col_pts = vec![44.0f32; cols];
            for (j, h) in tbl.headers.iter().enumerate() {
                let w = estimate_pdf_text_width(&sanitize_pdf_winansi(h), 8.2, true, false) + 14.0;
                max_col_pts[j] = max_col_pts[j].max(w);
            }
            for row in &tbl.rows {
                for (j, cell) in row.iter().enumerate().take(cols) {
                    let w = estimate_pdf_text_width(&sanitize_pdf_winansi(cell), 8.0, false, false)
                        + 14.0;
                    max_col_pts[j] = max_col_pts[j].max(w);
                }
            }
            let total_wanted: f32 = max_col_pts.iter().sum();
            let col_widths: Vec<f32> = max_col_pts
                .iter()
                .map(|w| (w / total_wanted) * FULL_W)
                .collect();

            let wrap_row_cells =
                |cells: &[String], font: FontRole, size: f32| -> Vec<Vec<String>> {
                    (0..cols)
                        .map(|j| {
                            let txt = cells.get(j).map(String::as_str).unwrap_or("");
                            let safe = sanitize_pdf_winansi(txt);
                            let lines = wrap_words_by_pts(
                                &safe,
                                (col_widths[j] - 10.0).max(28.0),
                                size,
                                font.is_bold(),
                                false,
                            );
                            if lines.is_empty() {
                                vec![String::new()]
                            } else {
                                lines
                            }
                        })
                        .collect()
                };

            let cap_lines = wrap_for_pts(&cap_full, FontRole::Bold, 8.6, 11.8, FULL_W, navy, 0.0);
            let hdr_wrapped = if !tbl.headers.is_empty() {
                Some(wrap_row_cells(&tbl.headers, FontRole::Bold, 8.1))
            } else {
                None
            };
            let hdr_h = hdr_wrapped
                .as_ref()
                .map(|hw| hw.iter().map(|c| c.len()).max().unwrap_or(1) as f32 * 11.0 + 6.0)
                .unwrap_or(0.0);
            let rows_wrapped: Vec<(Vec<Vec<String>>, f32)> = tbl
                .rows
                .iter()
                .map(|r| {
                    let rw = wrap_row_cells(r, FontRole::Regular, 7.9);
                    let rh = rw.iter().map(|c| c.len()).max().unwrap_or(1) as f32 * 10.6 + 5.0;
                    (rw, rh)
                })
                .collect();
            let cap_h: f32 = cap_lines.iter().map(|l| l.leading).sum::<f32>() + 4.0;
            let first_row_h = rows_wrapped.first().map(|(_, h)| *h).unwrap_or(0.0);
            if y - (cap_h + hdr_h + first_row_h) < MARGIN_BOTTOM {
                pages_streams.push(std::mem::take(&mut cur).into_bytes());
                y = PAGE_H - MARGIN_TOP;
            }

            // Caption
            for line in &cap_lines {
                let _ = writeln!(
                    cur,
                    "BT {:.3} {:.3} {:.3} rg /F2 8.6 Tf 1 0 0 1 {MARGIN_X:.1} {y:.1} Tm ({}) Tj ET",
                    navy.0,
                    navy.1,
                    navy.2,
                    escape_pdf_literal(&line.text)
                );
                y -= line.leading;
            }
            y -= 2.0;

            let draw_table_header = |cur: &mut String, y: &mut f32| {
                let top_y = *y + 3.0;
                // Top Booktabs rule (1.4pt navy)
                let _ = writeln!(
                    cur,
                    "q 1.4 w {:.3} {:.3} {:.3} RG {MARGIN_X:.1} {top_y:.1} m {:.1} {top_y:.1} l S Q",
                    navy.0,
                    navy.1,
                    navy.2,
                    PAGE_W - MARGIN_X
                );
                if let Some(hw) = &hdr_wrapped {
                    let bot_y = top_y - hdr_h;
                    let _ = writeln!(
                        cur,
                        "q 0.933 0.949 0.965 rg {MARGIN_X:.1} {bot_y:.1} {FULL_W:.1} {hdr_h:.1} re f \
                         0.75 w {:.3} {:.3} {:.3} RG {MARGIN_X:.1} {bot_y:.1} m {:.1} {bot_y:.1} l S Q",
                        navy.0,
                        navy.1,
                        navy.2,
                        PAGE_W - MARGIN_X
                    );
                    let mut cx = MARGIN_X + 5.0;
                    for j in 0..cols {
                        let mut cy = top_y - 10.5;
                        for seg in &hw[j] {
                            if !seg.is_empty() {
                                let _ = writeln!(
                                    cur,
                                    "BT {:.3} {:.3} {:.3} rg /F2 8.1 Tf 1 0 0 1 {cx:.1} {cy:.1} Tm ({}) Tj ET",
                                    ink.0,
                                    ink.1,
                                    ink.2,
                                    escape_pdf_literal(seg)
                                );
                            }
                            cy -= 11.0;
                        }
                        cx += col_widths[j];
                    }
                    *y = bot_y - 3.0;
                }
            };

            draw_table_header(&mut cur, &mut y);
            for (r_idx, (rw, rh)) in rows_wrapped.iter().enumerate() {
                if y - rh < MARGIN_BOTTOM {
                    let rule_y = y + 3.0;
                    let _ = writeln!(
                        cur,
                        "q 1.2 w {:.3} {:.3} {:.3} RG {MARGIN_X:.1} {rule_y:.1} m {:.1} {rule_y:.1} l S Q",
                        navy.0,
                        navy.1,
                        navy.2,
                        PAGE_W - MARGIN_X
                    );
                    pages_streams.push(std::mem::take(&mut cur).into_bytes());
                    y = PAGE_H - MARGIN_TOP;
                    draw_table_header(&mut cur, &mut y);
                }
                let row_top = y + 3.0;
                let row_bot = row_top - rh;
                if r_idx % 2 == 1 {
                    let _ = writeln!(
                        cur,
                        "q 0.984 0.988 0.994 rg {MARGIN_X:.1} {row_bot:.1} {FULL_W:.1} {rh:.1} re f Q"
                    );
                }
                let mut cx = MARGIN_X + 5.0;
                for j in 0..cols {
                    let mut cy = row_top - 10.0;
                    for seg in &rw[j] {
                        if !seg.is_empty() {
                            let _ = writeln!(
                                cur,
                                "BT {:.3} {:.3} {:.3} rg /F1 7.9 Tf 1 0 0 1 {cx:.1} {cy:.1} Tm ({}) Tj ET",
                                ink.0,
                                ink.1,
                                ink.2,
                                escape_pdf_literal(seg)
                            );
                        }
                        cy -= 10.6;
                    }
                    cx += col_widths[j];
                }
                let _ = writeln!(
                    cur,
                    "q 0.35 w 0.886 0.910 0.941 RG {MARGIN_X:.1} {row_bot:.1} m {:.1} {row_bot:.1} l S Q",
                    PAGE_W - MARGIN_X
                );
                y = row_bot - 3.0;
            }
            // Bottom Booktabs rule
            let end_y = y + 3.0;
            let _ = writeln!(
                cur,
                "q 1.4 w {:.3} {:.3} {:.3} RG {MARGIN_X:.1} {end_y:.1} m {:.1} {end_y:.1} l S Q",
                navy.0,
                navy.1,
                navy.2,
                PAGE_W - MARGIN_X
            );
            y = end_y - 14.0;
            col = 0;
            col_top_y = y;
            if col_top_y - 50.0 < MARGIN_BOTTOM {
                pages_streams.push(std::mem::take(&mut cur).into_bytes());
                col_top_y = PAGE_H - MARGIN_TOP;
                y = col_top_y;
            }
        }
    }

    // 5. Figures (in two-column flow with continuous shaded box)
    if !canonical.figures.is_empty() {
        let fig_hdr = wrap_for_pts("Figures", FontRole::Bold, 10.1, 13.8, COL_W, navy, 0.0);
        next_col_or_page(
            &mut col,
            &mut y,
            &mut col_top_y,
            &mut pages_streams,
            &mut cur,
            34.0,
        );
        for line in &fig_hdr {
            let _ = writeln!(
                cur,
                "BT {:.3} {:.3} {:.3} rg /F2 10.1 Tf 1 0 0 1 {:.1} {y:.1} Tm ({}) Tj ET",
                navy.0,
                navy.1,
                navy.2,
                COL_X[col],
                escape_pdf_literal(&line.text)
            );
            y -= line.leading;
        }
        let ry = y + 9.5;
        let _ = writeln!(
            cur,
            "q 0.55 w 0.796 0.835 0.882 RG {:.1} {ry:.1} m {:.1} {ry:.1} l S Q",
            COL_X[col],
            COL_X[col] + COL_W
        );
        y -= 3.5;

        for fig in &canonical.figures {
            let cap_prefix = fig.label.as_deref().unwrap_or("Figure");
            let cap_full = match &fig.caption {
                Some(c) if !c.is_empty() => format!("{cap_prefix}. {c}"),
                _ => cap_prefix.to_string(),
            };
            let flines = wrap_for_pts(
                &cap_full,
                FontRole::Regular,
                8.3,
                11.4,
                COL_W - 14.0,
                ink,
                7.0,
            );
            let fbox_h = 6.0 + flines.iter().map(|l| l.leading).sum::<f32>() + 4.0;
            next_col_or_page(
                &mut col,
                &mut y,
                &mut col_top_y,
                &mut pages_streams,
                &mut cur,
                fbox_h + 4.0,
            );
            let ftop = y + 4.0;
            let fbot = ftop - fbox_h;
            let _ = writeln!(
                cur,
                "q 0.973 0.980 0.988 rg {:.1} {fbot:.1} {COL_W:.1} {fbox_h:.1} re f \
                 0.5 w 0.796 0.835 0.882 RG {:.1} {fbot:.1} {COL_W:.1} {fbox_h:.1} re S \
                 {:.3} {:.3} {:.3} rg {:.1} {fbot:.1} 2.0 {fbox_h:.1} re f Q",
                COL_X[col], COL_X[col], navy.0, navy.1, navy.2, COL_X[col]
            );
            y -= 5.0;
            for line in flines {
                let _ = writeln!(
                    cur,
                    "BT {:.3} {:.3} {:.3} rg /F1 8.3 Tf 1 0 0 1 {:.1} {y:.1} Tm ({}) Tj ET",
                    ink.0,
                    ink.1,
                    ink.2,
                    COL_X[col] + line.indent,
                    escape_pdf_literal(&line.text)
                );
                y -= line.leading;
            }
            y = fbot - 7.0;
        }
    }

    // 6. Hanging-Indent Two-Column References
    if !canonical.references.is_empty() {
        next_col_or_page(
            &mut col,
            &mut y,
            &mut col_top_y,
            &mut pages_streams,
            &mut cur,
            34.0,
        );
        if y < col_top_y - 1.0 {
            y -= 4.0;
        }
        let _ = writeln!(
            cur,
            "BT {:.3} {:.3} {:.3} rg /F2 10.1 Tf 1 0 0 1 {:.1} {y:.1} Tm (References) Tj ET",
            navy.0, navy.1, navy.2, COL_X[col]
        );
        y -= 13.8;
        let ry = y + 9.5;
        let _ = writeln!(
            cur,
            "q 0.55 w 0.796 0.835 0.882 RG {:.1} {ry:.1} m {:.1} {ry:.1} l S Q",
            COL_X[col],
            COL_X[col] + COL_W
        );
        y -= 3.0;

        for (idx, r) in canonical.references.iter().enumerate() {
            let num = r
                .citation_number
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| {
                    if s.ends_with('.') || s.starts_with('[') {
                        s.to_string()
                    } else {
                        format!("{s}.")
                    }
                })
                .unwrap_or_else(|| format!("[{}]", idx + 1));
            let rlines = wrap_for_pts(
                &r.text,
                FontRole::Serif,
                7.8,
                10.4,
                COL_W - 18.0,
                slate,
                18.0,
            );
            let rh = rlines.iter().map(|l| l.leading).sum::<f32>();
            next_col_or_page(
                &mut col,
                &mut y,
                &mut col_top_y,
                &mut pages_streams,
                &mut cur,
                rh.min(22.0),
            );
            let _ = writeln!(
                cur,
                "BT {:.3} {:.3} {:.3} rg /F2 7.6 Tf 1 0 0 1 {:.1} {y:.1} Tm ({}) Tj ET",
                navy.0,
                navy.1,
                navy.2,
                COL_X[col],
                escape_pdf_literal(&num)
            );
            for line in rlines {
                next_col_or_page(
                    &mut col,
                    &mut y,
                    &mut col_top_y,
                    &mut pages_streams,
                    &mut cur,
                    line.leading,
                );
                let _ = writeln!(
                    cur,
                    "BT {:.3} {:.3} {:.3} rg /F5 7.8 Tf 1 0 0 1 {:.1} {y:.1} Tm ({}) Tj ET",
                    slate.0,
                    slate.1,
                    slate.2,
                    COL_X[col] + line.indent,
                    escape_pdf_literal(&line.text)
                );
                y -= line.leading;
            }
            y -= 2.0;
        }
    }

    if !cur.is_empty() || pages_streams.is_empty() {
        pages_streams.push(cur.into_bytes());
    }

    let total_pages = pages_streams.len();
    let mut doc = Document::with_version("1.4");

    let add_type1_font = |doc: &mut Document, base_font: &[u8]| -> lopdf::ObjectId {
        doc.add_object(Object::Dictionary(
            [
                (b"Type".to_vec(), Object::Name(b"Font".to_vec())),
                (b"Subtype".to_vec(), Object::Name(b"Type1".to_vec())),
                (b"BaseFont".to_vec(), Object::Name(base_font.to_vec())),
                (
                    b"Encoding".to_vec(),
                    Object::Name(b"WinAnsiEncoding".to_vec()),
                ),
            ]
            .into_iter()
            .collect::<Dictionary>(),
        ))
    };

    let f1 = add_type1_font(&mut doc, b"Helvetica");
    let f2 = add_type1_font(&mut doc, b"Helvetica-Bold");
    let f3 = add_type1_font(&mut doc, b"Courier");
    let f4 = add_type1_font(&mut doc, b"Helvetica-Oblique");
    let f5 = add_type1_font(&mut doc, b"Times-Roman");
    let f6 = add_type1_font(&mut doc, b"Times-Bold");

    let fonts_dict: Dictionary = [
        (b"F1".to_vec(), Object::Reference(f1)),
        (b"F2".to_vec(), Object::Reference(f2)),
        (b"F3".to_vec(), Object::Reference(f3)),
        (b"F4".to_vec(), Object::Reference(f4)),
        (b"F5".to_vec(), Object::Reference(f5)),
        (b"F6".to_vec(), Object::Reference(f6)),
    ]
    .into_iter()
    .collect();

    let short_title =
        fit_pdf_text_boundary(&sanitize_pdf_winansi(&canonical.title), 255.0, 7.3, false);
    let header_doi = sanitize_pdf_winansi(canonical.doi.as_deref().unwrap_or(&journal_short));
    let sample_pn_w = estimate_pdf_text_width(
        &format!("Page {total_pages} of {total_pages}"),
        7.5,
        true,
        false,
    );
    let footer_max_w = (FULL_W - sample_pn_w - 18.0).max(220.0);
    let footer_colophon = fit_pdf_text_boundary(
        &sanitize_pdf_winansi(&canonical.provenance_note),
        footer_max_w,
        7.3,
        false,
    );

    let mut page_ids = Vec::with_capacity(total_pages);
    for (idx, mut stream_bytes) in pages_streams.into_iter().enumerate() {
        let mut chrome = String::new();
        if idx > 0 {
            let hdr_left = escape_pdf_literal(&short_title);
            let hdr_right = escape_pdf_literal(&header_doi);
            let hdr_r_w = estimate_pdf_text_width(&header_doi, 7.3, false, false);
            let hdr_rx = (PAGE_W - MARGIN_X - hdr_r_w).max(320.0);
            let _ = writeln!(
                chrome,
                "q 0.45 w 0.796 0.835 0.882 RG {MARGIN_X:.1} 758.0 m {:.1} 758.0 l S Q\n\
                 BT 0.35 0.40 0.48 rg /F1 7.3 Tf 1 0 0 1 {MARGIN_X:.1} 763.0 Tm ({hdr_left}) Tj ET\n\
                 BT 0.35 0.40 0.48 rg /F1 7.3 Tf 1 0 0 1 {hdr_rx:.1} 763.0 Tm ({hdr_right}) Tj ET",
                PAGE_W - MARGIN_X
            );
        }
        let page_num_str = format!("Page {} of {}", idx + 1, total_pages);
        let pn_w = estimate_pdf_text_width(&page_num_str, 7.5, false, false);
        let pn_x = PAGE_W - MARGIN_X - pn_w;
        let _ = writeln!(
            chrome,
            "q 0.45 w 0.796 0.835 0.882 RG {MARGIN_X:.1} 34.0 m {:.1} 34.0 l S Q\n\
             BT 0.38 0.44 0.52 rg /F1 7.3 Tf 1 0 0 1 {MARGIN_X:.1} 22.0 Tm ({}) Tj ET\n\
             BT 0.38 0.44 0.52 rg /F2 7.5 Tf 1 0 0 1 {pn_x:.1} 22.0 Tm ({}) Tj ET",
            PAGE_W - MARGIN_X,
            escape_pdf_literal(&footer_colophon),
            escape_pdf_literal(&page_num_str)
        );
        stream_bytes.extend_from_slice(chrome.as_bytes());
        let page_id = doc.add_object(Object::Dictionary(
            [
                (b"Type".to_vec(), Object::Name(b"Page".to_vec())),
                (
                    b"MediaBox".to_vec(),
                    Object::Array(vec![0.into(), 0.into(), 612.into(), 792.into()]),
                ),
                (
                    b"Resources".to_vec(),
                    Object::Dictionary(
                        [(b"Font".to_vec(), Object::Dictionary(fonts_dict.clone()))]
                            .into_iter()
                            .collect::<Dictionary>(),
                    ),
                ),
            ]
            .into_iter()
            .collect::<Dictionary>(),
        ));
        doc.add_page_contents(page_id, stream_bytes)
            .map_err(|e| FetchError::Verification(format!("lopdf page content failed: {e}")))?;
        page_ids.push(page_id);
    }

    let kids: Vec<Object> = page_ids.iter().copied().map(Object::Reference).collect();
    let pages_id = doc.add_object(Object::Dictionary(
        [
            (b"Type".to_vec(), Object::Name(b"Pages".to_vec())),
            (b"Count".to_vec(), Object::Integer(total_pages as i64)),
            (b"Kids".to_vec(), Object::Array(kids)),
        ]
        .into_iter()
        .collect::<Dictionary>(),
    ));
    for pid in &page_ids {
        if let Ok(Object::Dictionary(dict)) = doc.get_object_mut(*pid) {
            dict.set(b"Parent", Object::Reference(pages_id));
        }
    }

    let catalog_id = doc.add_object(Object::Dictionary(
        [
            (b"Type".to_vec(), Object::Name(b"Catalog".to_vec())),
            (b"Pages".to_vec(), Object::Reference(pages_id)),
        ]
        .into_iter()
        .collect::<Dictionary>(),
    ));
    doc.trailer.set(b"Root", Object::Reference(catalog_id));

    let author_str = canonical
        .authors
        .iter()
        .map(|a| a.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let subject_str = canonical
        .doi
        .as_deref()
        .map(|d| format!("DOI:{d}"))
        .unwrap_or_else(|| canonical.provenance_note.clone());
    let info_id = doc.add_object(Object::Dictionary(
        [
            (
                b"Title".to_vec(),
                Object::String(
                    sanitize_pdf_winansi(&canonical.title).into_bytes(),
                    StringFormat::Literal,
                ),
            ),
            (
                b"Author".to_vec(),
                Object::String(
                    sanitize_pdf_winansi(&author_str).into_bytes(),
                    StringFormat::Literal,
                ),
            ),
            (
                b"Subject".to_vec(),
                Object::String(
                    sanitize_pdf_winansi(&subject_str).into_bytes(),
                    StringFormat::Literal,
                ),
            ),
            (
                b"Creator".to_vec(),
                Object::String(b"Paperforge-fetch".to_vec(), StringFormat::Literal),
            ),
            (
                b"Producer".to_vec(),
                Object::String(
                    b"paperforge-fetch/format_adapter (lopdf-journal-2col)".to_vec(),
                    StringFormat::Literal,
                ),
            ),
        ]
        .into_iter()
        .collect::<Dictionary>(),
    ));
    doc.trailer.set(b"Info", Object::Reference(info_id));

    let mut out = Vec::new();
    doc.save_to(&mut out)
        .map_err(|e| FetchError::Verification(format!("lopdf save failed: {e}")))?;
    Ok(out)
}

/// Live in-memory journal PDF renderer for UI preview & on-demand export.
/// Uses Tier A headless Chromium `Page.printToPDF` when `browser` is supplied
/// and produces a verified PDF, falling back automatically to Tier B pure-Rust
/// `lopdf` journal typesetting.
pub async fn render_journal_pdf_bytes(
    canonical: &CanonicalFulltext,
    browser: Option<&BrowserManager>,
) -> Result<RenderedJournalPdf> {
    let verify_ref = merged_verify_ref(None, canonical);
    if let Some(bm) = browser {
        let html = render_printable_html(canonical);
        if let Ok(bytes) = bm.print_html_to_pdf(&html).await {
            let verification = verify::verify_pdf_bytes(&bytes, &verify_ref);
            if verification.ok {
                return Ok(RenderedJournalPdf {
                    sha256: sha256_hex(&bytes),
                    filename: suggested_journal_pdf_filename(canonical),
                    engine: PdfSynthEngine::BrowserPrintToPdf,
                    verification,
                    bytes,
                });
            }
        }
    }
    let bytes = synthesize_pdf_from_canonical(canonical)?;
    let verification = verify::verify_pdf_bytes(&bytes, &verify_ref);
    if !verification.ok {
        return Err(FetchError::Verification(format!(
            "synthesized journal PDF failed verification: {}",
            verification.reason
        )));
    }
    Ok(RenderedJournalPdf {
        sha256: sha256_hex(&bytes),
        filename: suggested_journal_pdf_filename(canonical),
        engine: PdfSynthEngine::LopdfPureRust,
        verification,
        bytes,
    })
}

/// Render a journal-typeset PDF and atomically write it to `out_path`.
pub async fn render_journal_pdf_to_path(
    canonical: &CanonicalFulltext,
    out_path: &Path,
    browser: Option<&BrowserManager>,
) -> Result<RenderedJournalPdf> {
    let mut rendered = render_journal_pdf_bytes(canonical, browser).await?;
    write_atomic(out_path, &rendered.bytes)?;
    if let Some(name) = out_path.file_name().and_then(|n| n.to_str()) {
        if !name.is_empty() {
            rendered.filename = name.to_string();
        }
    }
    Ok(rendered)
}

/// Ensure a valid, verified PDF exists for an artifact (`Pdf`, `JatsXml`, or `Html`)
/// using pure-Rust `lopdf` synthesis when `format != Format::Pdf`.
pub fn ensure_pdf(
    artifact_path: &Path,
    format: Format,
    expected: Option<&PaperRef>,
    out_pdf_path: Option<&Path>,
    opts: &EnsurePdfOptions,
) -> Result<EnsuredPdf> {
    if format == Format::Pdf {
        let bytes = std::fs::read(artifact_path)?;
        let verify_ref = expected.cloned().unwrap_or_default();
        let verification = verify::verify_pdf_bytes(&bytes, &verify_ref);
        return Ok(EnsuredPdf {
            pdf_path: artifact_path.to_path_buf(),
            sha256: sha256_hex(&bytes),
            bytes: bytes.len() as u64,
            origin: PdfOrigin::NativePublisherPdf,
            engine: PdfSynthEngine::NativeExisting,
            verification,
            canonical_json_path: None,
            fulltext_md_path: None,
        });
    }

    let target_pdf = out_pdf_path
        .map(PathBuf::from)
        .unwrap_or_else(|| default_synthesized_pdf_path(artifact_path));
    let canonical = extract_canonical(artifact_path, format, expected)?;
    let origin = match format {
        Format::JatsXml => PdfOrigin::SynthesizedFromJatsXml,
        Format::Html => PdfOrigin::SynthesizedFromHtml,
        Format::Pdf => PdfOrigin::NativePublisherPdf,
    };

    let verify_ref = merged_verify_ref(expected, &canonical);
    let pdf_bytes = if !opts.overwrite && target_pdf.is_file() {
        let existing = std::fs::read(&target_pdf)?;
        if verify::verify_pdf_bytes(&existing, &verify_ref).ok {
            existing
        } else {
            let built = synthesize_pdf_from_canonical(&canonical)?;
            write_atomic(&target_pdf, &built)?;
            built
        }
    } else {
        let built = synthesize_pdf_from_canonical(&canonical)?;
        write_atomic(&target_pdf, &built)?;
        built
    };

    let verification = verify::verify_pdf_bytes(&pdf_bytes, &verify_ref);
    if !verification.ok {
        return Err(FetchError::Verification(format!(
            "synthesized PDF failed verification: {}",
            verification.reason
        )));
    }

    Ok(EnsuredPdf {
        pdf_path: target_pdf,
        sha256: sha256_hex(&pdf_bytes),
        bytes: pdf_bytes.len() as u64,
        origin,
        engine: PdfSynthEngine::LopdfPureRust,
        verification,
        canonical_json_path: None,
        fulltext_md_path: None,
    })
}

/// Async version of [`ensure_pdf`] that tries headless Chrome CDP `Page.printToPDF`
/// via [`BrowserManager::print_html_to_pdf`] when `opts.prefer_browser` and
/// `browser` are provided, automatically falling back to pure-Rust `lopdf`
/// synthesis if browser printing is unavailable or fails verification.
pub async fn ensure_pdf_with_browser(
    artifact_path: &Path,
    format: Format,
    expected: Option<&PaperRef>,
    out_pdf_path: Option<&Path>,
    opts: &EnsurePdfOptions,
    browser: Option<&BrowserManager>,
) -> Result<EnsuredPdf> {
    if format == Format::Pdf || !opts.prefer_browser || browser.is_none() {
        return ensure_pdf(artifact_path, format, expected, out_pdf_path, opts);
    }

    let target_pdf = out_pdf_path
        .map(PathBuf::from)
        .unwrap_or_else(|| default_synthesized_pdf_path(artifact_path));
    let canonical = extract_canonical(artifact_path, format, expected)?;
    let verify_ref = merged_verify_ref(expected, &canonical);
    let origin = match format {
        Format::JatsXml => PdfOrigin::SynthesizedFromJatsXml,
        Format::Html => PdfOrigin::SynthesizedFromHtml,
        Format::Pdf => PdfOrigin::NativePublisherPdf,
    };

    if !opts.overwrite && target_pdf.is_file() {
        let existing = std::fs::read(&target_pdf)?;
        let verification = verify::verify_pdf_bytes(&existing, &verify_ref);
        if verification.ok {
            return Ok(EnsuredPdf {
                pdf_path: target_pdf,
                sha256: sha256_hex(&existing),
                bytes: existing.len() as u64,
                origin,
                engine: PdfSynthEngine::LopdfPureRust,
                verification,
                canonical_json_path: None,
                fulltext_md_path: None,
            });
        }
    }

    if let Some(bm) = browser {
        let printable = render_printable_html(&canonical);
        if let Ok(pdf_bytes) = bm.print_html_to_pdf(&printable).await {
            let verification = verify::verify_pdf_bytes(&pdf_bytes, &verify_ref);
            if verification.ok {
                write_atomic(&target_pdf, &pdf_bytes)?;
                return Ok(EnsuredPdf {
                    pdf_path: target_pdf,
                    sha256: sha256_hex(&pdf_bytes),
                    bytes: pdf_bytes.len() as u64,
                    origin,
                    engine: PdfSynthEngine::BrowserPrintToPdf,
                    verification,
                    canonical_json_path: None,
                    fulltext_md_path: None,
                });
            }
        }
    }

    // Automatic fallback to pure-Rust lopdf synthesis
    ensure_pdf(artifact_path, format, expected, Some(&target_pdf), opts)
}

// ---------------------------------------------------------------------------
// Per-result adapter & PaperForge Import Bundle Exporter
// ---------------------------------------------------------------------------

/// Adapt a single fetched [`PaperResult`] into PaperForge-ready artifacts
/// (`canonical.json`, `fulltext.md`, `blocks.raw.jsonl`, and synthesized
/// `.rendered.pdf` when `original_format != Format::Pdf`).
pub fn adapt_result_for_paperforge(
    result: &PaperResult,
    sidecar_dir: Option<&Path>,
    extract_pdf_markdown: bool,
) -> Result<FormatAdaptationInfo> {
    let artifact = result.artifact.as_ref().ok_or_else(|| {
        FetchError::InvalidInput("cannot adapt PaperResult without verified artifact".into())
    })?;
    let expected = paper_ref_from_result(result);
    let si_paths = discover_sibling_si(&artifact.path);

    if artifact.format == Format::Pdf {
        let mut canonical_path = None;
        let mut fulltext_path = None;
        if extract_pdf_markdown {
            if let Ok(canonical) = extract_canonical_from_pdf(&artifact.path, Some(&expected)) {
                let dir = sidecar_dir
                    .unwrap_or_else(|| artifact.path.parent().unwrap_or_else(|| Path::new(".")));
                let stem = file_stem_or_key(&artifact.path, &expected);
                let c_path = dir.join(format!("{stem}.canonical.json"));
                let m_path = dir.join(format!("{stem}.md"));
                write_atomic(&c_path, &serde_json::to_vec_pretty(&canonical)?)?;
                write_atomic(&m_path, render_markdown(&canonical).as_bytes())?;
                canonical_path = Some(c_path);
                fulltext_path = Some(m_path);
            }
        }
        return Ok(FormatAdaptationInfo {
            original_format: Some(Format::Pdf),
            pdf_origin: Some(PdfOrigin::NativePublisherPdf.as_str().to_string()),
            synthesized_pdf_path: None,
            canonical_json_path: canonical_path,
            fulltext_md_path: fulltext_path,
            paperforge_ready: true,
            si_paths,
        });
    }

    let dir =
        sidecar_dir.unwrap_or_else(|| artifact.path.parent().unwrap_or_else(|| Path::new(".")));
    let stem = file_stem_or_key(&artifact.path, &expected);
    let canonical = extract_canonical(&artifact.path, artifact.format, Some(&expected))?;
    let ensured = ensure_pdf(
        &artifact.path,
        artifact.format,
        Some(&expected),
        Some(&dir.join(format!("{stem}.rendered.pdf"))),
        &EnsurePdfOptions::default(),
    )?;

    let c_path = dir.join(format!("{stem}.canonical.json"));
    let m_path = dir.join(format!("{stem}.md"));
    let b_path = dir.join(format!("{stem}.blocks.raw.jsonl"));
    write_atomic(&c_path, &serde_json::to_vec_pretty(&canonical)?)?;
    write_atomic(&m_path, render_markdown(&canonical).as_bytes())?;
    write_atomic(
        &b_path,
        render_paperforge_ocr_blocks_jsonl(&canonical, &expected.key()).as_bytes(),
    )?;

    Ok(FormatAdaptationInfo {
        original_format: Some(artifact.format),
        pdf_origin: Some(ensured.origin.as_str().to_string()),
        synthesized_pdf_path: Some(ensured.pdf_path),
        canonical_json_path: Some(c_path),
        fulltext_md_path: Some(m_path),
        paperforge_ready: true,
        si_paths,
    })
}

/// Export a slice of [`PaperResult`]s into a self-contained PaperForge import
/// bundle (`paperforge-manifest.v2.json` + original artifact + synthesized/native
/// `.pdf` + `canonical.json` + `fulltext.md` + `blocks.raw.jsonl`).
pub fn export_for_paperforge(
    results: &[PaperResult],
    bundle_dir: &Path,
) -> Result<PaperForgeExportBundle> {
    export_for_paperforge_sync_with_options(results, bundle_dir, &ExportBundleOptions::default())
}

/// Synchronous export with custom [`ExportBundleOptions`].
pub fn export_for_paperforge_sync_with_options(
    results: &[PaperResult],
    bundle_dir: &Path,
    opts: &ExportBundleOptions,
) -> Result<PaperForgeExportBundle> {
    export_bundle_core(results, bundle_dir, opts, None)
}

/// Async export supporting optional Tier A headless Chrome `Page.printToPDF`
/// synthesis via [`BrowserManager`], with automatic fallback to pure-Rust `lopdf`.
pub async fn export_for_paperforge_with_options(
    results: &[PaperResult],
    bundle_dir: &Path,
    opts: &ExportBundleOptions,
    browser: Option<&BrowserManager>,
) -> Result<PaperForgeExportBundle> {
    if !opts.prefer_browser_pdf || browser.is_none() {
        return export_bundle_core(results, bundle_dir, opts, None);
    }
    let mut pre_synthesized: HashMap<usize, Vec<u8>> = HashMap::new();
    if let Some(bm) = browser {
        for (idx, res) in results.iter().enumerate() {
            let Some(art) = res.artifact.as_ref() else {
                continue;
            };
            if art.format == Format::Pdf || !art.verification.ok {
                continue;
            }
            let expected = paper_ref_from_result(res);
            if let Ok(canonical) = extract_canonical(&art.path, art.format, Some(&expected)) {
                let html = render_printable_html(&canonical);
                if let Ok(pdf_bytes) = bm.print_html_to_pdf(&html).await {
                    let vref = merged_verify_ref(Some(&expected), &canonical);
                    if verify::verify_pdf_bytes(&pdf_bytes, &vref).ok {
                        pre_synthesized.insert(idx, pdf_bytes);
                    }
                }
            }
        }
    }
    export_bundle_core(results, bundle_dir, opts, Some(&pre_synthesized))
}

fn export_bundle_core(
    results: &[PaperResult],
    bundle_dir: &Path,
    opts: &ExportBundleOptions,
    browser_pdfs: Option<&HashMap<usize, Vec<u8>>>,
) -> Result<PaperForgeExportBundle> {
    std::fs::create_dir_all(bundle_dir)?;
    let papers_root = bundle_dir.join("papers");
    std::fs::create_dir_all(&papers_root)?;

    let mut items = Vec::new();
    let mut skipped = Vec::new();
    let mut ready_count = 0usize;
    let mut synthesized_pdf_count = 0usize;

    for (idx, res) in results.iter().enumerate() {
        let expected = paper_ref_from_result(res);
        let key = expected.key();
        let Some(art) = res.artifact.as_ref() else {
            skipped.push(PaperForgeSkippedItem {
                key,
                doi: res.doi.clone(),
                status: res.status.as_str().to_string(),
                reason: res.message.clone(),
            });
            continue;
        };
        if !res.status.is_success() || !art.verification.ok || !art.path.is_file() {
            skipped.push(PaperForgeSkippedItem {
                key,
                doi: res.doi.clone(),
                status: res.status.as_str().to_string(),
                reason: Some(if !art.verification.ok {
                    art.verification.reason.clone()
                } else {
                    format!("artifact file missing: {}", art.path.display())
                }),
            });
            continue;
        }

        let stem = expected.safe_filename();
        let item_dir = papers_root.join(&stem);
        std::fs::create_dir_all(&item_dir)?;

        let original_bytes = std::fs::read(&art.path)?;
        let original_sha256 = sha256_hex(&original_bytes);
        let orig_ext = match art.format {
            Format::Pdf => "pdf",
            Format::JatsXml => "xml",
            Format::Html => "html",
        };
        let original_dest = if opts.copy_artifacts {
            let dst = item_dir.join(format!("source.{orig_ext}"));
            write_atomic(&dst, &original_bytes)?;
            dst
        } else {
            art.path.clone()
        };

        let supplementary_files = if opts.discover_supplementary {
            let found = discover_sibling_si(&art.path);
            if opts.copy_artifacts && !found.is_empty() {
                let si_dir = item_dir.join("supplementary");
                std::fs::create_dir_all(&si_dir)?;
                let mut copied = Vec::with_capacity(found.len());
                for src in found {
                    if let Some(name) = src.file_name() {
                        let dst = si_dir.join(name);
                        if std::fs::copy(&src, &dst).is_ok() {
                            copied.push(dst);
                        }
                    }
                }
                copied
            } else {
                found
            }
        } else {
            Vec::new()
        };

        let canonical_opt = match art.format {
            Format::JatsXml | Format::Html => Some(extract_canonical_bytes(
                &original_bytes,
                art.format,
                Some(&expected),
            )?),
            Format::Pdf if opts.extract_pdf_markdown => {
                extract_canonical_from_pdf_bytes(&original_bytes, Some(&expected)).ok()
            }
            Format::Pdf => None,
        };

        let mut canonical_json_path = None;
        let mut fulltext_md_path = None;
        let mut blocks_raw_jsonl_path = None;
        if let Some(canonical) = &canonical_opt {
            let c_path = item_dir.join("canonical.json");
            let m_path = item_dir.join("fulltext.md");
            let b_path = item_dir.join("blocks.raw.jsonl");
            write_atomic(&c_path, &serde_json::to_vec_pretty(canonical)?)?;
            write_atomic(&m_path, render_markdown(canonical).as_bytes())?;
            write_atomic(
                &b_path,
                render_paperforge_ocr_blocks_jsonl(canonical, &key).as_bytes(),
            )?;
            canonical_json_path = Some(c_path);
            fulltext_md_path = Some(m_path);
            blocks_raw_jsonl_path = Some(b_path);
        }

        let (pdf_path, pdf_sha256, pdf_origin, pdf_engine, synthesized_pdf_path, verification) =
            match art.format {
                Format::Pdf => (
                    original_dest.clone(),
                    original_sha256.clone(),
                    PdfOrigin::NativePublisherPdf,
                    PdfSynthEngine::NativeExisting,
                    None,
                    art.verification.clone(),
                ),
                Format::JatsXml | Format::Html => {
                    let canonical = canonical_opt.as_ref().expect("extracted above");
                    let origin = if art.format == Format::JatsXml {
                        PdfOrigin::SynthesizedFromJatsXml
                    } else {
                        PdfOrigin::SynthesizedFromHtml
                    };
                    let pdf_dest = item_dir.join(format!("{stem}.rendered.pdf"));
                    let (pdf_bytes, engine) =
                        if let Some(b_bytes) = browser_pdfs.and_then(|map| map.get(&idx)) {
                            (b_bytes.clone(), PdfSynthEngine::BrowserPrintToPdf)
                        } else {
                            (
                                synthesize_pdf_from_canonical(canonical)?,
                                PdfSynthEngine::LopdfPureRust,
                            )
                        };
                    let vref = merged_verify_ref(Some(&expected), canonical);
                    let v = verify::verify_pdf_bytes(&pdf_bytes, &vref);
                    if !v.ok {
                        return Err(FetchError::Verification(format!(
                            "synthesized PDF for {key} failed verify_pdf: {}",
                            v.reason
                        )));
                    }
                    write_atomic(&pdf_dest, &pdf_bytes)?;
                    synthesized_pdf_count += 1;
                    (
                        pdf_dest.clone(),
                        sha256_hex(&pdf_bytes),
                        origin,
                        engine,
                        Some(pdf_dest),
                        v,
                    )
                }
            };

        let paperforge_ready = verification.ok;
        if paperforge_ready {
            ready_count += 1;
        }
        let ocr_bypass_recommended = matches!(art.format, Format::JatsXml | Format::Html)
            && canonical_json_path.is_some()
            && fulltext_md_path.is_some()
            && blocks_raw_jsonl_path.is_some();

        items.push(PaperForgeExportItem {
            key,
            doi: res
                .doi
                .clone()
                .or_else(|| canonical_opt.as_ref().and_then(|c| c.doi.clone())),
            pmid: res.pmid.clone(),
            pmcid: res.pmcid.clone(),
            arxiv_id: res.arxiv_id.clone(),
            title: canonical_opt
                .as_ref()
                .map(|c| c.title.clone())
                .filter(|t| !t.is_empty()),
            year: canonical_opt.as_ref().and_then(|c| c.year),
            original_format: art.format,
            original_path: original_dest,
            original_sha256,
            pdf_path: pdf_path.clone(),
            pdf_sha256,
            pdf_origin,
            pdf_engine,
            synthesized_pdf_path,
            canonical_json_path,
            fulltext_md_path,
            blocks_raw_jsonl_path,
            supplementary_files,
            zotero_key: res.zotero_key.clone(),
            zotero_attach_path: pdf_path,
            paperforge_ready,
            ocr_bypass_recommended,
            verification,
        });
    }

    let manifest_path = bundle_dir.join("paperforge-manifest.v2.json");
    let bundle = PaperForgeExportBundle {
        schema: EXPORT_BUNDLE_SCHEMA.into(),
        generated_at_epoch_secs: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        bundle_dir: bundle_dir.to_path_buf(),
        manifest_path: manifest_path.clone(),
        count: items.len(),
        ready_count,
        synthesized_pdf_count,
        items,
        skipped,
    };
    write_atomic(&manifest_path, &serde_json::to_vec_pretty(&bundle)?)?;
    Ok(bundle)
}

/// Convenience helper for converting a [`PaperResult`]'s [`Artifact`] path into
/// a verified PDF path for Zotero `attach_pdf` (returns the existing path when
/// already a PDF, or synthesizes `<stem>.pdf` when JATS XML / HTML).
pub fn resolve_zotero_pdf_path(result: &PaperResult) -> Result<PathBuf> {
    let art = result
        .artifact
        .as_ref()
        .ok_or_else(|| FetchError::InvalidInput("PaperResult has no verified artifact".into()))?;
    if art.format == Format::Pdf {
        return Ok(art.path.clone());
    }
    let expected = paper_ref_from_result(result);
    let ensured = ensure_pdf(
        &art.path,
        art.format,
        Some(&expected),
        None,
        &EnsurePdfOptions::default(),
    )?;
    Ok(ensured.pdf_path)
}

// ---------------------------------------------------------------------------
// Lightweight XML DOM parser (for JATS XML without extra Cargo crates)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum XmlNode {
    Element(XmlElement),
    Text(String),
}

#[derive(Debug, Clone)]
struct XmlElement {
    name: String,
    attrs: Vec<(String, String)>,
    children: Vec<XmlNode>,
}

impl XmlElement {
    fn local_name(&self) -> &str {
        self.name
            .rsplit_once(':')
            .map(|(_, local)| local)
            .unwrap_or(&self.name)
    }

    fn name_ci(&self) -> Option<&str> {
        Some(self.local_name())
    }

    fn attr(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| {
                let lk = k.rsplit_once(':').map(|(_, l)| l).unwrap_or(k);
                k.eq_ignore_ascii_case(key) || lk.eq_ignore_ascii_case(key)
            })
            .map(|(_, v)| v.as_str())
    }

    fn inner_text(&self) -> String {
        let mut out = String::new();
        self.collect_text(&mut out);
        out
    }

    fn collect_text(&self, out: &mut String) {
        for child in &self.children {
            match child {
                XmlNode::Text(t) => out.push_str(t),
                XmlNode::Element(el) => {
                    let lname = el.local_name().to_ascii_lowercase();
                    if lname == "break" {
                        out.push(' ');
                    } else {
                        el.collect_text(out);
                    }
                    if matches!(
                        lname.as_str(),
                        "surname" | "given-names" | "p" | "title" | "td" | "th"
                    ) && !out.ends_with(char::is_whitespace)
                    {
                        out.push(' ');
                    }
                }
            }
        }
    }

    fn element_children(&self) -> impl Iterator<Item = &XmlElement> {
        self.children.iter().filter_map(|n| match n {
            XmlNode::Element(e) => Some(e),
            XmlNode::Text(_) => None,
        })
    }
}

fn parse_xml_root(input: &str) -> Option<XmlElement> {
    let bytes = input.as_bytes();
    let mut pos = 0usize;
    let mut stack: Vec<XmlElement> = Vec::new();
    let mut root: Option<XmlElement> = None;

    while pos < bytes.len() {
        if let Some(lt_rel) = input[pos..].find('<') {
            let text_slice = &input[pos..pos + lt_rel];
            if !text_slice.is_empty() {
                if let Some(top) = stack.last_mut() {
                    let decoded = decode_xml_entities(text_slice);
                    top.children.push(XmlNode::Text(decoded));
                }
            }
            pos += lt_rel;

            if input[pos..].starts_with("<!--") {
                if let Some(end) = input[pos + 4..].find("-->") {
                    pos += 4 + end + 3;
                    continue;
                }
                break;
            }
            if input[pos..].starts_with("<![CDATA[") {
                if let Some(end) = input[pos + 9..].find("]]>") {
                    let cdata = &input[pos + 9..pos + 9 + end];
                    if let Some(top) = stack.last_mut() {
                        top.children.push(XmlNode::Text(cdata.to_string()));
                    }
                    pos += 9 + end + 3;
                    continue;
                }
                break;
            }
            if input[pos..].starts_with("<?") {
                if let Some(end) = input[pos + 2..].find("?>") {
                    pos += 2 + end + 2;
                    continue;
                }
                break;
            }
            if input[pos..].starts_with("<!") {
                pos = skip_xml_declaration(input, pos);
                continue;
            }

            let Some(gt_rel) = find_tag_close(&input[pos..]) else {
                break;
            };
            let tag_inner = &input[pos + 1..pos + gt_rel];
            pos += gt_rel + 1;

            let trimmed = tag_inner.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(closing) = trimmed.strip_prefix('/') {
                let close_name = closing.trim();
                // Pop matching element (tolerant of minor unclosed JATS formatting tags)
                if let Some(match_idx) = stack
                    .iter()
                    .rposition(|e| e.name.eq_ignore_ascii_case(close_name))
                {
                    while stack.len() > match_idx {
                        let finished = stack.pop().unwrap();
                        if let Some(parent) = stack.last_mut() {
                            parent.children.push(XmlNode::Element(finished));
                        } else {
                            root = Some(finished);
                        }
                    }
                }
                continue;
            }

            let (self_closing, content) = if let Some(stripped) = trimmed.strip_suffix('/') {
                (true, stripped.trim())
            } else {
                (false, trimmed)
            };
            let (name, attrs) = parse_tag_name_and_attrs(content);
            if name.is_empty() {
                continue;
            }
            let el = XmlElement {
                name,
                attrs,
                children: Vec::new(),
            };
            if self_closing {
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(XmlNode::Element(el));
                } else if root.is_none() {
                    root = Some(el);
                }
            } else {
                stack.push(el);
            }
        } else {
            let tail = &input[pos..];
            if !tail.is_empty() {
                if let Some(top) = stack.last_mut() {
                    top.children.push(XmlNode::Text(decode_xml_entities(tail)));
                }
            }
            break;
        }
    }

    while let Some(finished) = stack.pop() {
        if let Some(parent) = stack.last_mut() {
            parent.children.push(XmlNode::Element(finished));
        } else {
            root = Some(finished);
        }
    }
    root
}

fn skip_xml_declaration(input: &str, start: usize) -> usize {
    let mut depth = 0usize;
    let mut in_quote: Option<char> = None;
    for (off, ch) in input[start..].char_indices() {
        if let Some(q) = in_quote {
            if ch == q {
                in_quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => in_quote = Some(ch),
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            '>' if depth == 0 => return start + off + 1,
            _ => {}
        }
    }
    input.len()
}

fn find_tag_close(s: &str) -> Option<usize> {
    let mut in_quote: Option<char> = None;
    for (idx, ch) in s.char_indices().skip(1) {
        if let Some(q) = in_quote {
            if ch == q {
                in_quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => in_quote = Some(ch),
            '>' => return Some(idx),
            _ => {}
        }
    }
    None
}

fn parse_tag_name_and_attrs(s: &str) -> (String, Vec<(String, String)>) {
    let mut chars = s.char_indices().peekable();
    let mut name_end = s.len();
    while let Some(&(i, ch)) = chars.peek() {
        if ch.is_whitespace() {
            name_end = i;
            break;
        }
        chars.next();
    }
    let name = s[..name_end].to_string();
    let mut rest = s[name_end..].trim_start();
    let mut attrs = Vec::new();
    while !rest.is_empty() {
        let Some(eq) = rest.find('=') else {
            break;
        };
        let key = rest[..eq].trim().to_string();
        rest = rest[eq + 1..].trim_start();
        let (val, after) = if let Some(q) = rest.chars().next().filter(|&c| c == '"' || c == '\'') {
            let inner = &rest[1..];
            if let Some(end_q) = inner.find(q) {
                (&inner[..end_q], inner[end_q + 1..].trim_start())
            } else {
                (inner, "")
            }
        } else {
            let end_v = rest.find(char::is_whitespace).unwrap_or(rest.len());
            (&rest[..end_v], rest[end_v..].trim_start())
        };
        if !key.is_empty() {
            attrs.push((key, decode_xml_entities(val)));
        }
        rest = after;
    }
    (name, attrs)
}

fn decode_xml_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after_amp = &rest[amp + 1..];
        if let Some(semi) = after_amp.find(';').filter(|&idx| idx <= 12) {
            let entity = &after_amp[..semi];
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                "ndash" => Some('–'),
                "mdash" => Some('—'),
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
                rest = &after_amp[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after_amp;
    }
    out.push_str(rest);
    out
}

// ---------------------------------------------------------------------------
// JATS XML extraction helpers
// ---------------------------------------------------------------------------

fn find_child_ci<'a>(el: &'a XmlElement, name: &str) -> Option<&'a XmlElement> {
    el.element_children()
        .find(|c| c.local_name().eq_ignore_ascii_case(name))
}

fn find_descendant_ci<'a>(el: &'a XmlElement, names: &[&str]) -> Option<&'a XmlElement> {
    if names
        .iter()
        .any(|n| el.local_name().eq_ignore_ascii_case(n))
    {
        return Some(el);
    }
    for c in el.element_children() {
        if let Some(found) = find_descendant_ci(c, names) {
            return Some(found);
        }
    }
    None
}

fn first_child_path_text(el: &XmlElement, path: &[&str]) -> Option<String> {
    let mut cur = el;
    for seg in path {
        cur = find_child_ci(cur, seg)?;
    }
    let txt = collapse_ws(&cur.inner_text());
    (!txt.is_empty()).then_some(txt)
}

fn first_descendant_text(el: &XmlElement, name: &str) -> Option<String> {
    let found = find_descendant_ci(el, &[name])?;
    let txt = collapse_ws(&found.inner_text());
    (!txt.is_empty()).then_some(txt)
}

fn find_article_id(article: &XmlElement, pub_id_type: &str) -> Option<String> {
    let meta = find_child_ci(article, "front")
        .and_then(|f| find_child_ci(f, "article-meta"))
        .unwrap_or(article);
    for child in meta.element_children() {
        if child.local_name().eq_ignore_ascii_case("article-id")
            && child
                .attr("pub-id-type")
                .is_some_and(|t| t.eq_ignore_ascii_case(pub_id_type))
        {
            let val = collapse_ws(&child.inner_text());
            if !val.is_empty() {
                return Some(val);
            }
        }
    }
    None
}

fn extract_jats_year(article: &XmlElement) -> Option<u16> {
    let meta = find_child_ci(article, "front").and_then(|f| find_child_ci(f, "article-meta"))?;
    for child in meta.element_children() {
        if child.local_name().eq_ignore_ascii_case("pub-date") {
            if let Some(yr) = find_child_ci(child, "year")
                .and_then(|y| collapse_ws(&y.inner_text()).parse::<u16>().ok())
            {
                return Some(yr);
            }
        }
    }
    None
}

fn extract_jats_authors(article: &XmlElement) -> Vec<CanonicalAuthor> {
    let Some(meta) = find_child_ci(article, "front").and_then(|f| find_child_ci(f, "article-meta"))
    else {
        return Vec::new();
    };
    let mut aff_map: HashMap<String, String> = HashMap::new();
    for child in meta.element_children() {
        if child.local_name().eq_ignore_ascii_case("aff") {
            if let Some(id) = child.attr("id") {
                let txt = collapse_ws(&child.inner_text());
                if !txt.is_empty() {
                    aff_map.insert(id.to_string(), txt);
                }
            }
        } else if child.local_name().eq_ignore_ascii_case("contrib-group") {
            for sub in child.element_children() {
                if sub.local_name().eq_ignore_ascii_case("aff") {
                    if let Some(id) = sub.attr("id") {
                        let txt = collapse_ws(&sub.inner_text());
                        if !txt.is_empty() {
                            aff_map.insert(id.to_string(), txt);
                        }
                    }
                }
            }
        }
    }

    let mut authors = Vec::new();
    for cg in meta
        .element_children()
        .filter(|c| c.local_name().eq_ignore_ascii_case("contrib-group"))
    {
        for contrib in cg.element_children() {
            if !contrib.local_name().eq_ignore_ascii_case("contrib") {
                continue;
            }
            if contrib
                .attr("contrib-type")
                .is_some_and(|t| !t.eq_ignore_ascii_case("author"))
            {
                continue;
            }
            let name = if let Some(n) = find_child_ci(contrib, "name") {
                let given = find_child_ci(n, "given-names")
                    .map(|g| collapse_ws(&g.inner_text()))
                    .unwrap_or_default();
                let surname = find_child_ci(n, "surname")
                    .map(|s| collapse_ws(&s.inner_text()))
                    .unwrap_or_default();
                collapse_ws(&format!("{given} {surname}"))
            } else if let Some(sn) = find_child_ci(contrib, "string-name") {
                collapse_ws(&sn.inner_text())
            } else if let Some(collab) = find_child_ci(contrib, "collab") {
                collapse_ws(&collab.inner_text())
            } else {
                String::new()
            };
            if name.is_empty() {
                continue;
            }
            let orcid = contrib
                .element_children()
                .find(|c| {
                    c.local_name().eq_ignore_ascii_case("contrib-id")
                        && c.attr("contrib-id-type")
                            .is_some_and(|t| t.eq_ignore_ascii_case("orcid"))
                })
                .map(|c| collapse_ws(&c.inner_text()))
                .filter(|s| !s.is_empty());
            let affiliation = contrib
                .element_children()
                .find(|c| {
                    c.local_name().eq_ignore_ascii_case("xref")
                        && c.attr("ref-type")
                            .is_some_and(|t| t.eq_ignore_ascii_case("aff"))
                })
                .and_then(|x| x.attr("rid"))
                .and_then(|rid| aff_map.get(rid))
                .cloned();
            authors.push(CanonicalAuthor {
                name,
                affiliation,
                orcid,
            });
        }
    }
    authors
}

fn extract_jats_keywords(article: &XmlElement) -> Vec<String> {
    let Some(meta) = find_child_ci(article, "front").and_then(|f| find_child_ci(f, "article-meta"))
    else {
        return Vec::new();
    };
    let mut kwds = Vec::new();
    for kg in meta
        .element_children()
        .filter(|c| c.local_name().eq_ignore_ascii_case("kwd-group"))
    {
        for k in kg
            .element_children()
            .filter(|c| c.local_name().eq_ignore_ascii_case("kwd"))
        {
            let txt = collapse_ws(&k.inner_text());
            if !txt.is_empty() {
                kwds.push(txt);
            }
        }
    }
    kwds
}

fn extract_jats_abstract(article: &XmlElement) -> Option<String> {
    let meta = find_child_ci(article, "front").and_then(|f| find_child_ci(f, "article-meta"))?;
    let abs = find_child_ci(meta, "abstract")?;
    let mut parts = Vec::new();
    for child in abs.element_children() {
        match child.local_name().to_ascii_lowercase().as_str() {
            "p" => {
                let txt = collapse_ws(&child.inner_text());
                if !txt.is_empty() {
                    parts.push(txt);
                }
            }
            "sec" => {
                let sub_title = find_child_ci(child, "title")
                    .map(|t| collapse_ws(&t.inner_text()))
                    .unwrap_or_default();
                let mut body = Vec::new();
                for p in child
                    .element_children()
                    .filter(|c| c.local_name().eq_ignore_ascii_case("p"))
                {
                    let txt = collapse_ws(&p.inner_text());
                    if !txt.is_empty() {
                        body.push(txt);
                    }
                }
                if !body.is_empty() {
                    if sub_title.is_empty() {
                        parts.push(body.join(" "));
                    } else {
                        parts.push(format!("{sub_title}: {}", body.join(" ")));
                    }
                }
            }
            _ => {}
        }
    }
    if parts.is_empty() {
        let txt = collapse_ws(&abs.inner_text());
        (!txt.is_empty()).then_some(txt)
    } else {
        Some(parts.join("\n\n"))
    }
}

fn extract_jats_sec(
    sec: &XmlElement,
    level: u8,
    sec_seq: &mut usize,
    para_seq: &mut usize,
    tables: &mut Vec<CanonicalTable>,
    figures: &mut Vec<CanonicalFigure>,
) -> CanonicalSection {
    *sec_seq += 1;
    let id = sec
        .attr("id")
        .map(String::from)
        .unwrap_or_else(|| format!("sec_{sec_seq}"));
    let sec_type = sec.attr("sec-type").map(String::from);
    let heading = find_child_ci(sec, "title")
        .map(|t| collapse_ws(&t.inner_text()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("Section {sec_seq}"));

    let mut paragraphs = Vec::new();
    let mut subsections = Vec::new();
    let mut content_order = Vec::new();

    for child in sec.element_children() {
        match child.local_name().to_ascii_lowercase().as_str() {
            "p" | "disp-formula" | "formula" => {
                push_jats_paragraph(
                    child,
                    &id,
                    para_seq,
                    &mut paragraphs,
                    &mut content_order,
                    None,
                );
            }
            "list" => {
                let ordered = child.attr("list-type").is_some_and(|t| {
                    t.eq_ignore_ascii_case("order") || t.eq_ignore_ascii_case("ordered")
                });
                for (idx, item) in child
                    .element_children()
                    .filter(|e| e.local_name().eq_ignore_ascii_case("list-item"))
                    .enumerate()
                {
                    push_jats_paragraph(
                        item,
                        &id,
                        para_seq,
                        &mut paragraphs,
                        &mut content_order,
                        Some(if ordered {
                            format!("{}.", idx + 1)
                        } else {
                            "*".into()
                        }),
                    );
                }
            }
            "statement" | "boxed-text" => {
                extract_jats_nested_content(
                    child,
                    &id,
                    para_seq,
                    &mut paragraphs,
                    &mut content_order,
                    tables,
                    figures,
                );
            }
            "sec" => {
                if is_jats_ref_list_sec(child) {
                    continue;
                }
                let sub = extract_jats_sec(
                    child,
                    (level + 1).min(6),
                    sec_seq,
                    para_seq,
                    tables,
                    figures,
                );
                if !sub.paragraphs.is_empty() || !sub.subsections.is_empty() {
                    subsections.push(sub);
                    content_order.push(SectionItem::Subsection(subsections.len() - 1));
                }
            }
            "table-wrap" => {
                if let Some(tbl) = extract_jats_table_wrap(child, tables.len() + 1) {
                    tables.push(tbl);
                }
            }
            "fig" => {
                if let Some(fig) = extract_jats_fig(child, figures.len() + 1) {
                    figures.push(fig);
                }
            }
            _ => {}
        }
    }

    CanonicalSection {
        id,
        level,
        heading,
        sec_type,
        paragraphs,
        subsections,
        content_order,
    }
}

fn push_jats_paragraph(
    el: &XmlElement,
    section_id: &str,
    para_seq: &mut usize,
    paragraphs: &mut Vec<CanonicalParagraph>,
    content_order: &mut Vec<SectionItem>,
    prefix: Option<String>,
) {
    let text = collapse_ws(&el.inner_text());
    if text.is_empty() {
        return;
    }
    *para_seq += 1;
    let text = prefix.map_or(text.clone(), |prefix| format!("{prefix} {text}"));
    paragraphs.push(CanonicalParagraph {
        id: format!("p_{para_seq:03}"),
        text,
        source_locator: Some(format!("sec[@id={section_id}]")),
    });
    content_order.push(SectionItem::Paragraph(paragraphs.len() - 1));
}

fn extract_jats_nested_content(
    parent: &XmlElement,
    section_id: &str,
    para_seq: &mut usize,
    paragraphs: &mut Vec<CanonicalParagraph>,
    content_order: &mut Vec<SectionItem>,
    tables: &mut Vec<CanonicalTable>,
    figures: &mut Vec<CanonicalFigure>,
) {
    for child in parent.element_children() {
        match child.local_name().to_ascii_lowercase().as_str() {
            "p" | "disp-formula" | "formula" => {
                push_jats_paragraph(child, section_id, para_seq, paragraphs, content_order, None)
            }
            "list" => {
                let ordered = child.attr("list-type").is_some_and(|t| {
                    t.eq_ignore_ascii_case("order") || t.eq_ignore_ascii_case("ordered")
                });
                for (idx, item) in child
                    .element_children()
                    .filter(|e| e.local_name().eq_ignore_ascii_case("list-item"))
                    .enumerate()
                {
                    push_jats_paragraph(
                        item,
                        section_id,
                        para_seq,
                        paragraphs,
                        content_order,
                        Some(if ordered {
                            format!("{}.", idx + 1)
                        } else {
                            "*".into()
                        }),
                    );
                }
            }
            "statement" | "boxed-text" => extract_jats_nested_content(
                child,
                section_id,
                para_seq,
                paragraphs,
                content_order,
                tables,
                figures,
            ),
            "table-wrap" => {
                if let Some(tbl) = extract_jats_table_wrap(child, tables.len() + 1) {
                    tables.push(tbl);
                }
            }
            "fig" => {
                if let Some(fig) = extract_jats_fig(child, figures.len() + 1) {
                    figures.push(fig);
                }
            }
            _ => {}
        }
    }
}

fn extract_jats_table_wrap(tw: &XmlElement, seq: usize) -> Option<CanonicalTable> {
    let id = tw
        .attr("id")
        .map(String::from)
        .unwrap_or_else(|| format!("tbl_{seq}"));
    let label = find_child_ci(tw, "label")
        .map(|l| collapse_ws(&l.inner_text()))
        .filter(|s| !s.is_empty());
    let caption = find_child_ci(tw, "caption")
        .map(|c| collapse_ws(&c.inner_text()))
        .filter(|s| !s.is_empty());

    let mut headers = Vec::new();
    let mut rows = Vec::new();
    if let Some(tbl) = find_descendant_ci(tw, &["table"]) {
        if let Some(thead) = find_child_ci(tbl, "thead") {
            if let Some(tr) = find_child_ci(thead, "tr") {
                for cell in tr.element_children() {
                    if matches!(cell.local_name().to_ascii_lowercase().as_str(), "th" | "td") {
                        headers.push(collapse_ws(&cell.inner_text()));
                    }
                }
            }
        }
        let body_containers: Vec<&XmlElement> = tbl
            .element_children()
            .filter(|c| c.local_name().eq_ignore_ascii_case("tbody"))
            .collect();
        let row_parents = if body_containers.is_empty() {
            vec![tbl]
        } else {
            body_containers
        };
        for parent in row_parents {
            for tr in parent
                .element_children()
                .filter(|c| c.local_name().eq_ignore_ascii_case("tr"))
            {
                let cells: Vec<String> = tr
                    .element_children()
                    .filter(|c| matches!(c.local_name().to_ascii_lowercase().as_str(), "td" | "th"))
                    .map(|c| collapse_ws(&c.inner_text()))
                    .collect();
                if !cells.is_empty() {
                    if headers.is_empty()
                        && rows.is_empty()
                        && tr
                            .element_children()
                            .all(|c| c.local_name().eq_ignore_ascii_case("th"))
                    {
                        headers = cells;
                    } else {
                        rows.push(cells);
                    }
                }
            }
        }
    }

    if caption.is_none() && headers.is_empty() && rows.is_empty() {
        return None;
    }
    let mut table = CanonicalTable {
        id,
        label,
        caption,
        headers,
        rows,
        raw_html: None,
    };
    table.raw_html = Some(render_canonical_table_html(&table));
    Some(table)
}

fn extract_jats_fig(fig: &XmlElement, seq: usize) -> Option<CanonicalFigure> {
    let id = fig
        .attr("id")
        .map(String::from)
        .unwrap_or_else(|| format!("fig_{seq}"));
    let label = find_child_ci(fig, "label")
        .map(|l| collapse_ws(&l.inner_text()))
        .filter(|s| !s.is_empty());
    let caption = find_child_ci(fig, "caption")
        .map(|c| collapse_ws(&c.inner_text()))
        .filter(|s| !s.is_empty());
    let graphic_href = find_descendant_ci(fig, &["graphic"])
        .and_then(|g| g.attr("href"))
        .map(String::from);
    if caption.is_none() && label.is_none() && graphic_href.is_none() {
        return None;
    }
    Some(CanonicalFigure {
        id,
        label,
        caption,
        graphic_href,
    })
}

fn collect_jats_floats(
    article: &XmlElement,
    tables: &mut Vec<CanonicalTable>,
    figures: &mut Vec<CanonicalFigure>,
) {
    let existing_tbl_ids: HashSet<String> = tables.iter().map(|t| t.id.clone()).collect();
    let existing_fig_ids: HashSet<String> = figures.iter().map(|f| f.id.clone()).collect();
    for container_name in ["floats-group", "back"] {
        if let Some(container) = find_child_ci(article, container_name) {
            for child in container.element_children() {
                if child.local_name().eq_ignore_ascii_case("table-wrap") {
                    if let Some(t) = extract_jats_table_wrap(child, tables.len() + 1) {
                        if !existing_tbl_ids.contains(&t.id) {
                            tables.push(t);
                        }
                    }
                } else if child.local_name().eq_ignore_ascii_case("fig") {
                    if let Some(f) = extract_jats_fig(child, figures.len() + 1) {
                        if !existing_fig_ids.contains(&f.id) {
                            figures.push(f);
                        }
                    }
                }
            }
        }
    }
}

fn is_jats_ref_list_sec(sec: &XmlElement) -> bool {
    if sec
        .attr("sec-type")
        .is_some_and(|t| t.eq_ignore_ascii_case("ref-list"))
    {
        return true;
    }
    // Wrapper <sec> containing a <ref-list> and no body paragraphs
    let has_ref_list = find_descendant_ci(sec, &["ref-list"]).is_some();
    let has_body_p = sec
        .element_children()
        .any(|c| c.local_name().eq_ignore_ascii_case("p"));
    has_ref_list && !has_body_p
}

fn collect_jats_ref_lists<'a>(el: &'a XmlElement, out: &mut Vec<&'a XmlElement>) {
    if el.local_name().eq_ignore_ascii_case("ref-list") {
        out.push(el);
    }
    for child in el.element_children() {
        collect_jats_ref_lists(child, out);
    }
}

fn find_jats_ref_identifier(el: &XmlElement, id_type: &str) -> Option<String> {
    for child in el.element_children() {
        let lname = child.local_name();
        if lname.eq_ignore_ascii_case("pub-id")
            && child
                .attr("pub-id-type")
                .is_some_and(|t| t.eq_ignore_ascii_case(id_type))
        {
            let val = collapse_ws(&child.inner_text());
            if !val.is_empty() {
                return Some(val);
            }
        }
        if lname.eq_ignore_ascii_case("ext-link")
            && child
                .attr("ext-link-type")
                .is_some_and(|t| t.eq_ignore_ascii_case(id_type))
        {
            let val = child
                .attr("href")
                .map(collapse_ws)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| collapse_ws(&child.inner_text()));
            if !val.is_empty() {
                return Some(val);
            }
        }
        if let Some(nested) = find_jats_ref_identifier(child, id_type) {
            return Some(nested);
        }
    }
    None
}

fn extract_jats_references(article: &XmlElement) -> Vec<CanonicalReference> {
    // Support both NCBI PMC (<pmc-articleset>/<article>/<back>/<ref-list>)
    // and EuropePMC (<article>/<body>/<sec sec-type="ref-list">/.../<ref-list>).
    let mut ref_lists = Vec::new();
    collect_jats_ref_lists(article, &mut ref_lists);
    let mut refs = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    for rl in ref_lists {
        for r in rl
            .element_children()
            .filter(|c| c.local_name().eq_ignore_ascii_case("ref"))
        {
            let id = r
                .attr("id")
                .map(String::from)
                .unwrap_or_else(|| format!("ref_{}", refs.len() + 1));
            if !seen_ids.insert(id.clone()) {
                continue;
            }
            let citation_number = find_child_ci(r, "label")
                .map(|l| collapse_ws(&l.inner_text()))
                .filter(|s| !s.is_empty());
            let citation_el = find_child_ci(r, "mixed-citation")
                .or_else(|| find_child_ci(r, "element-citation"))
                .or_else(|| find_child_ci(r, "citation"))
                .unwrap_or(r);
            let text = collapse_ws(&citation_el.inner_text());
            if text.is_empty() {
                continue;
            }
            let doi = find_jats_ref_identifier(citation_el, "doi")
                .or_else(|| extract_doi_from_text(&text));
            let pmid = find_jats_ref_identifier(citation_el, "pmid");
            let year = find_descendant_ci(citation_el, &["year"])
                .map(|y| collapse_ws(&y.inner_text()))
                .filter(|s| !s.is_empty())
                .or_else(|| extract_year_from_str(&text).map(|y| y.to_string()));

            refs.push(CanonicalReference {
                id,
                citation_number,
                text,
                doi,
                pmid,
                year,
            });
        }
    }
    refs
}

// ---------------------------------------------------------------------------
// HTML extraction helpers
// ---------------------------------------------------------------------------

fn first_meta_content(doc: &Html, names: &[&str]) -> Option<String> {
    for name in names {
        let sel_str = format!("meta[name=\"{name}\"]");
        let Ok(sel) = Selector::parse(&sel_str) else {
            continue;
        };
        if let Some(el) = doc.select(&sel).next() {
            if let Some(content) = el.value().attr("content") {
                let clean = collapse_ws(content);
                if !clean.is_empty() {
                    return Some(clean);
                }
            }
        }
    }
    None
}

fn first_meta_property(doc: &Html, props: &[&str]) -> Option<String> {
    for prop in props {
        let sel_str = format!("meta[property=\"{prop}\"]");
        let Ok(sel) = Selector::parse(&sel_str) else {
            continue;
        };
        if let Some(el) = doc.select(&sel).next() {
            if let Some(content) = el.value().attr("content") {
                let clean = collapse_ws(content);
                if !clean.is_empty() {
                    return Some(clean);
                }
            }
        }
    }
    None
}

fn first_selector_text(doc: &Html, selector: &str) -> Option<String> {
    let sel = Selector::parse(selector).ok()?;
    let el = doc.select(&sel).next()?;
    let txt = collapse_ws(&el.text().collect::<Vec<_>>().join(" "));
    (!txt.is_empty()).then_some(txt)
}

fn extract_html_authors(doc: &Html) -> Vec<CanonicalAuthor> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for sel_str in [
        "meta[name=\"citation_author\"]",
        "meta[name=\"dc.creator\"]",
        "meta[name=\"DC.Creator\"]",
    ] {
        let Ok(sel) = Selector::parse(sel_str) else {
            continue;
        };
        for el in doc.select(&sel) {
            if let Some(c) = el.value().attr("content") {
                let name = collapse_ws(c);
                if !name.is_empty() && seen.insert(name.to_ascii_lowercase()) {
                    out.push(CanonicalAuthor {
                        name,
                        affiliation: None,
                        orcid: None,
                    });
                }
            }
        }
        if !out.is_empty() {
            break;
        }
    }
    out
}

fn extract_html_keywords(doc: &Html) -> Vec<String> {
    let mut out = Vec::new();
    for name in ["citation_keywords", "keywords"] {
        let sel_str = format!("meta[name=\"{name}\"]");
        let Ok(sel) = Selector::parse(&sel_str) else {
            continue;
        };
        for el in doc.select(&sel) {
            if let Some(c) = el.value().attr("content") {
                for part in c.split([';', ',']) {
                    let clean = collapse_ws(part);
                    if !clean.is_empty() {
                        out.push(clean);
                    }
                }
            }
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PublisherHtmlProfile {
    ScienceDirect,
    Wiley,
    SpringerNature,
    Bmj,
    OxfordAcademic,
    Lww,
    BoneAndJoint,
    Generic,
}

impl PublisherHtmlProfile {
    fn title_selector(self) -> &'static str {
        match self {
            Self::ScienceDirect => "h1.Head, span.title-text, .ArticleTitle",
            Self::Wiley => "h1.citation__title, .citation__title",
            Self::SpringerNature => "h1.c-article-title, .c-article-title",
            Self::Bmj => "h1.highwire-cite-title, .highwire-cite-title",
            Self::OxfordAcademic => "h1.wi-article-title, .wi-article-title",
            Self::Lww => "h1.ejp-article-title, .article-header__title",
            Self::BoneAndJoint => "h1.article__title, .bjj-article h1",
            Self::Generic => "article h1, main h1, h1.article-title, h1",
        }
    }

    fn container_selectors(self) -> &'static [&'static str] {
        match self {
            Self::ScienceDirect => &["#body", ".Body", "article", "main", "body"],
            Self::Wiley => &[
                "section.article-section__full",
                ".article__body",
                "article",
                "main",
                "body",
            ],
            Self::SpringerNature => &[
                ".c-article-body",
                "div.main-content",
                "article",
                "main",
                "body",
            ],
            Self::Bmj => &[
                ".article.fulltext-view",
                ".highwire-markup",
                "article",
                "main",
                "body",
            ],
            Self::OxfordAcademic => &[
                "div.widget-ArticleFulltext",
                ".article-full-text",
                "article",
                "main",
                "body",
            ],
            Self::Lww => &[
                ".ejp-article-body",
                ".article-full-text",
                "article",
                "main",
                "body",
            ],
            Self::BoneAndJoint => &[
                ".hlFld-Fulltext",
                ".article__body",
                ".bjj-article__body",
                ".bjj-article",
                "article",
                "main",
                "body",
            ],
            Self::Generic => &[
                "article",
                "main",
                "[role=\"main\"]",
                ".article-body",
                "#article-body",
                "body",
            ],
        }
    }

    fn author_selectors(self) -> &'static [&'static str] {
        match self {
            Self::ScienceDirect => &[
                ".AuthorGroups .author .given-name, .AuthorGroups .author .surname",
                ".author-group .text",
            ],
            Self::Wiley => &[".loa-authors .author-name", ".accordion-tabbed__tab-mobile"],
            Self::SpringerNature => &[
                ".c-article-author-list a[data-test=\"author-name\"]",
                ".c-article-author-list .c-article-author-list__item",
            ],
            Self::Bmj => &[".highwire-citation-author"],
            Self::OxfordAcademic => &[".al-author-name .linked-name"],
            Self::Lww => &[".ejp-author-name"],
            Self::BoneAndJoint => &[".loa-wrapper .author-name"],
            Self::Generic => &[],
        }
    }
}

fn detect_publisher_html_profile(doc: &Html, source_url: Option<&str>) -> PublisherHtmlProfile {
    let mut hint = source_url.unwrap_or("").to_ascii_lowercase();
    if let Ok(sel) = Selector::parse("link[rel=\"canonical\"]") {
        if let Some(el) = doc.select(&sel).next() {
            if let Some(href) = el.value().attr("href") {
                hint.push(' ');
                hint.push_str(&href.to_ascii_lowercase());
            }
        }
    }
    if hint.contains("sciencedirect.com")
        || first_selector_text(doc, ".AuthorGroups, #abstracts .abstract").is_some()
    {
        return PublisherHtmlProfile::ScienceDirect;
    }
    if hint.contains("onlinelibrary.wiley.com")
        || first_selector_text(doc, ".citation__title, .article-section__content").is_some()
    {
        return PublisherHtmlProfile::Wiley;
    }
    if hint.contains("link.springer.com")
        || hint.contains("nature.com")
        || hint.contains("biomedcentral.com")
        || first_selector_text(doc, ".c-article-title, .c-article-body").is_some()
    {
        return PublisherHtmlProfile::SpringerNature;
    }
    if hint.contains("bmj.com") || first_selector_text(doc, ".highwire-cite-title").is_some() {
        return PublisherHtmlProfile::Bmj;
    }
    if hint.contains("academic.oup.com") || first_selector_text(doc, ".wi-article-title").is_some()
    {
        return PublisherHtmlProfile::OxfordAcademic;
    }
    if hint.contains("journals.lww.com")
        || hint.contains("ovid.com")
        || first_selector_text(doc, ".ejp-article-title").is_some()
    {
        return PublisherHtmlProfile::Lww;
    }
    if hint.contains("boneandjoint.org.uk") || first_selector_text(doc, ".bjj-article").is_some() {
        return PublisherHtmlProfile::BoneAndJoint;
    }
    PublisherHtmlProfile::Generic
}

#[derive(Default)]
struct JsonLdMeta {
    title: Option<String>,
    doi: Option<String>,
    journal: Option<String>,
    year: Option<u16>,
    abstract_text: Option<String>,
    authors: Vec<CanonicalAuthor>,
    keywords: Vec<String>,
}

fn extract_json_ld_metadata(doc: &Html) -> JsonLdMeta {
    let mut out = JsonLdMeta::default();
    let Ok(sel) = Selector::parse("script[type=\"application/ld+json\"]") else {
        return out;
    };
    for script in doc.select(&sel) {
        let raw = script.text().collect::<String>();
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let candidates = match &val {
            serde_json::Value::Array(arr) => arr.iter().collect::<Vec<_>>(),
            serde_json::Value::Object(map) => {
                if let Some(serde_json::Value::Array(graph)) = map.get("@graph") {
                    graph.iter().collect::<Vec<_>>()
                } else {
                    vec![&val]
                }
            }
            _ => continue,
        };
        for item in candidates {
            let is_article = item.get("@type").and_then(|t| t.as_str()).is_some_and(|t| {
                let tl = t.to_ascii_lowercase();
                tl.contains("article") || tl.contains("scholarly")
            });
            if !is_article && item.get("headline").is_none() {
                continue;
            }
            if out.title.is_none() {
                out.title = item
                    .get("headline")
                    .or_else(|| item.get("name"))
                    .and_then(|v| v.as_str())
                    .map(collapse_ws)
                    .filter(|s| !s.is_empty());
            }
            if out.doi.is_none() {
                out.doi = item
                    .get("identifier")
                    .or_else(|| item.get("sameAs"))
                    .and_then(|v| v.as_str())
                    .and_then(normalize_doi_candidate);
            }
            if out.journal.is_none() {
                out.journal = item
                    .get("isPartOf")
                    .and_then(|p| p.get("name"))
                    .and_then(|v| v.as_str())
                    .map(collapse_ws)
                    .filter(|s| !s.is_empty());
            }
            if out.year.is_none() {
                out.year = item
                    .get("datePublished")
                    .and_then(|v| v.as_str())
                    .and_then(extract_year_from_str);
            }
            if out.abstract_text.is_none() {
                out.abstract_text = item
                    .get("description")
                    .and_then(|v| v.as_str())
                    .map(collapse_ws)
                    .filter(|s| !s.is_empty());
            }
            if out.authors.is_empty() {
                if let Some(arr) = item.get("author").and_then(|a| a.as_array()) {
                    for a in arr {
                        let name = a
                            .get("name")
                            .and_then(|v| v.as_str())
                            .or_else(|| a.as_str())
                            .map(collapse_ws)
                            .unwrap_or_default();
                        if !name.is_empty() {
                            out.authors.push(CanonicalAuthor {
                                name,
                                affiliation: a
                                    .get("affiliation")
                                    .and_then(|af| af.get("name"))
                                    .and_then(|v| v.as_str())
                                    .map(collapse_ws),
                                orcid: None,
                            });
                        }
                    }
                }
            }
            if out.keywords.is_empty() {
                if let Some(kw) = item.get("keywords") {
                    match kw {
                        serde_json::Value::String(s) => {
                            for p in s.split([',', ';']) {
                                let c = collapse_ws(p);
                                if !c.is_empty() {
                                    out.keywords.push(c);
                                }
                            }
                        }
                        serde_json::Value::Array(arr) => {
                            for k in arr {
                                if let Some(s) = k.as_str() {
                                    let c = collapse_ws(s);
                                    if !c.is_empty() {
                                        out.keywords.push(c);
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    out
}

fn extract_publisher_dom_authors(
    doc: &Html,
    profile: PublisherHtmlProfile,
) -> Vec<CanonicalAuthor> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for sel_str in profile.author_selectors() {
        let Ok(sel) = Selector::parse(sel_str) else {
            continue;
        };
        for el in doc.select(&sel) {
            let name = collapse_ws(&el.text().collect::<Vec<_>>().join(" "));
            if !name.is_empty() && seen.insert(name.to_ascii_lowercase()) {
                out.push(CanonicalAuthor {
                    name,
                    affiliation: None,
                    orcid: None,
                });
            }
        }
        if !out.is_empty() {
            break;
        }
    }
    out
}

fn select_primary_html_container_for_profile<'a>(
    doc: &'a Html,
    profile: PublisherHtmlProfile,
) -> Option<ElementRef<'a>> {
    for selector in profile.container_selectors() {
        if let Ok(sel) = Selector::parse(selector) {
            if let Some(el) = doc.select(&sel).next() {
                return Some(el);
            }
        }
    }
    None
}

struct HtmlWalkState {
    doc_title_norm: String,
    sections: Vec<CanonicalSection>,
    stack: Vec<CanonicalSection>,
    loose_paragraphs: Vec<CanonicalParagraph>,
    abstract_parts: Vec<String>,
    tables: Vec<CanonicalTable>,
    figures: Vec<CanonicalFigure>,
    references: Vec<CanonicalReference>,
    seen_para_hashes: HashSet<String>,
    sec_seq: usize,
    para_seq: usize,
}

impl HtmlWalkState {
    fn new(title: &str) -> Self {
        Self {
            doc_title_norm: collapse_ws(title).to_ascii_lowercase(),
            sections: Vec::new(),
            stack: Vec::new(),
            loose_paragraphs: Vec::new(),
            abstract_parts: Vec::new(),
            tables: Vec::new(),
            figures: Vec::new(),
            references: Vec::new(),
            seen_para_hashes: HashSet::new(),
            sec_seq: 0,
            para_seq: 0,
        }
    }

    fn flush_to_level(&mut self, target_level: u8) {
        while let Some(top) = self.stack.last() {
            if top.level < target_level {
                break;
            }
            let popped = self.stack.pop().unwrap();
            if let Some(parent) = self.stack.last_mut() {
                parent.subsections.push(popped);
            } else {
                self.sections.push(popped);
            }
        }
    }

    fn flush_open_sections(&mut self) {
        self.flush_to_level(0);
    }

    fn push_heading(&mut self, level: u8, heading: String, sec_type: Option<String>) {
        self.flush_to_level(level);
        self.sec_seq += 1;
        self.stack.push(CanonicalSection {
            id: format!("sec_{}", self.sec_seq),
            level,
            heading,
            sec_type,
            paragraphs: Vec::new(),
            subsections: Vec::new(),
            content_order: Vec::new(),
        });
    }

    fn push_paragraph(&mut self, text: String, locator: &str) {
        let clean = collapse_ws(&text);
        if clean.len() < 3 {
            return;
        }
        let key = clean.to_ascii_lowercase();
        if is_paywall_or_nav_boilerplate(&key) {
            return;
        }
        if key == self.doc_title_norm || !self.seen_para_hashes.insert(key) {
            return;
        }
        self.para_seq += 1;
        let para = CanonicalParagraph {
            id: format!("p_{:03}", self.para_seq),
            text: clean,
            source_locator: Some(locator.to_string()),
        };
        if let Some(top) = self.stack.last_mut() {
            top.paragraphs.push(para);
        } else {
            self.loose_paragraphs.push(para);
        }
    }
}

fn is_noise_html_element(el: ElementRef<'_>) -> bool {
    let tag = el.value().name().to_ascii_lowercase();
    if tag == "script" {
        // Preserve MathJax TeX scripts (`type="math/tex"`) for equation recovery
        return !el
            .value()
            .attr("type")
            .is_some_and(|t| t.to_ascii_lowercase().contains("math/tex"));
    }
    if matches!(
        tag.as_str(),
        "style" | "noscript" | "nav" | "footer" | "aside" | "svg" | "form" | "button" | "header"
    ) {
        return true;
    }
    if el.value().attr("aria-hidden") == Some("true")
        || matches!(
            el.value().attr("role"),
            Some("navigation") | Some("banner") | Some("dialog") | Some("menu") | Some("search")
        )
    {
        return true;
    }
    let class_id = format!(
        "{} {}",
        el.value().attr("class").unwrap_or(""),
        el.value().attr("id").unwrap_or("")
    )
    .to_ascii_lowercase();
    [
        "cookie",
        "advert",
        "banner",
        "sidebar",
        "breadcrumb",
        "share-links",
        "social",
        "metrics-widget",
        "elsevier-banner",
        "referencedby",
        "citing-articles",
        "related-articles",
        "c-article-metrics-bar",
        "c-article-share",
        "u-hide-print",
        "article-tools",
        "altmetric-embed",
        "copyright-statement",
        "toolbox",
        "paywall",
        "purchase",
        "access-options",
        "archive-browser",
        "newsletter",
        "recommender",
        "topbar",
        "dropdown",
        "modal",
        "login",
        "subscribe",
    ]
    .iter()
    .any(|kw| class_id.contains(kw))
}

fn collect_html_text_preserving_math(el: ElementRef<'_>) -> String {
    let mut out = String::new();
    fn walk(node: ElementRef<'_>, out: &mut String) {
        let tag = node.value().name().to_ascii_lowercase();
        if tag == "script"
            && node
                .value()
                .attr("type")
                .is_some_and(|t| t.to_ascii_lowercase().contains("math/tex"))
        {
            let tex = collapse_ws(&node.text().collect::<String>());
            if !tex.is_empty() {
                let is_display = node
                    .value()
                    .attr("type")
                    .is_some_and(|t| t.contains("mode=display"));
                if is_display {
                    let _ = write!(out, " $${tex}$$ ");
                } else {
                    let _ = write!(out, " ${tex}$ ");
                }
            }
            return;
        }
        if let Some(tex) = node.value().attr("data-tex") {
            let clean = collapse_ws(tex);
            if !clean.is_empty() {
                let _ = write!(out, " ${clean}$ ");
                return;
            }
        }
        if tag == "annotation"
            && node
                .value()
                .attr("encoding")
                .is_some_and(|e| e.to_ascii_lowercase().contains("tex"))
        {
            let tex = collapse_ws(&node.text().collect::<String>());
            if !tex.is_empty() {
                let _ = write!(out, " ${tex}$ ");
            }
            return;
        }
        for child in node.children() {
            match child.value() {
                scraper::node::Node::Text(t) => out.push_str(&t.text),
                scraper::node::Node::Element(_) => {
                    if let Some(child_el) = ElementRef::wrap(child) {
                        if !is_noise_html_element(child_el) {
                            walk(child_el, out);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    walk(el, &mut out);
    collapse_ws(&out)
}

fn is_reference_container(el: ElementRef<'_>) -> bool {
    let class_id = format!(
        "{} {}",
        el.value().attr("class").unwrap_or(""),
        el.value().attr("id").unwrap_or("")
    )
    .to_ascii_lowercase();
    class_id.contains("reference")
        || class_id.contains("ref-list")
        || class_id.contains("bibliography")
}

fn is_abstract_container(el: ElementRef<'_>) -> bool {
    let class_id = format!(
        "{} {}",
        el.value().attr("class").unwrap_or(""),
        el.value().attr("id").unwrap_or("")
    )
    .to_ascii_lowercase();
    class_id.contains("abstract")
}

fn walk_html_element(el: ElementRef<'_>, state: &mut HtmlWalkState) {
    if is_noise_html_element(el) {
        return;
    }
    let tag = el.value().name().to_ascii_lowercase();

    if matches!(tag.as_str(), "h1" | "h2" | "h3" | "h4" | "h5" | "h6") {
        let txt = collapse_ws(&el.text().collect::<Vec<_>>().join(" "));
        if txt.is_empty() {
            return;
        }
        if tag == "h1" && txt.to_ascii_lowercase() == state.doc_title_norm {
            return;
        }
        let raw_level = tag[1..].parse::<u8>().unwrap_or(2);
        let level = raw_level.saturating_sub(1).max(1);
        let sec_type = classify_heading_type(&txt);
        state.push_heading(level, txt, sec_type);
        return;
    }

    if tag == "table" {
        if let Some(tbl) = extract_html_table(el, state.tables.len() + 1) {
            state.tables.push(tbl);
        }
        return;
    }

    if tag == "figure" {
        if let Some(fig) = extract_html_figure(el, state.figures.len() + 1) {
            state.figures.push(fig);
        }
        return;
    }

    if is_reference_container(el) && matches!(tag.as_str(), "section" | "div" | "ol" | "ul") {
        extract_html_references(el, &mut state.references);
        if !state.references.is_empty() {
            return;
        }
    }

    if is_abstract_container(el) && state.abstract_parts.is_empty() {
        let mut p_texts = Vec::new();
        if let Ok(p_sel) = Selector::parse("p") {
            for p in el.select(&p_sel) {
                let t = collapse_ws(&p.text().collect::<Vec<_>>().join(" "));
                if !t.is_empty() {
                    p_texts.push(t);
                }
            }
        }
        if p_texts.is_empty() {
            let t = collapse_ws(&el.text().collect::<Vec<_>>().join(" "));
            let stripped = t.strip_prefix("Abstract").unwrap_or(&t).trim().to_string();
            if !stripped.is_empty() {
                p_texts.push(stripped);
            }
        }
        if !p_texts.is_empty() {
            state.abstract_parts = p_texts;
            return;
        }
    }

    if matches!(tag.as_str(), "p" | "blockquote") {
        let txt = collect_html_text_preserving_math(el);
        state.push_paragraph(txt, &format!("html:{tag}"));
        return;
    }

    if tag == "li" {
        let txt = collect_html_text_preserving_math(el);
        state.push_paragraph(format!("- {}", collapse_ws(&txt)), "html:li");
        return;
    }

    for child in el.children() {
        if let Some(child_el) = ElementRef::wrap(child) {
            walk_html_element(child_el, state);
        }
    }
}

fn extract_html_table(el: ElementRef<'_>, seq: usize) -> Option<CanonicalTable> {
    let id = el
        .value()
        .attr("id")
        .map(String::from)
        .unwrap_or_else(|| format!("tbl_{seq}"));
    let caption = Selector::parse("caption")
        .ok()
        .and_then(|s| el.select(&s).next())
        .map(|c| collapse_ws(&c.text().collect::<Vec<_>>().join(" ")))
        .filter(|s| !s.is_empty());

    let mut headers = Vec::new();
    let mut rows = Vec::new();
    let tr_sel = Selector::parse("tr").ok()?;
    let cell_sel = Selector::parse("th, td").ok()?;

    for (idx, tr) in el.select(&tr_sel).enumerate() {
        let cells: Vec<String> = tr
            .select(&cell_sel)
            .map(|c| collapse_ws(&c.text().collect::<Vec<_>>().join(" ")))
            .collect();
        if cells.is_empty() {
            continue;
        }
        let all_th = tr.select(&cell_sel).all(|c| c.value().name() == "th");
        if idx == 0 && all_th && headers.is_empty() {
            headers = cells;
        } else {
            rows.push(cells);
        }
    }

    if caption.is_none() && headers.is_empty() && rows.is_empty() {
        return None;
    }
    let mut table = CanonicalTable {
        id,
        label: Some(format!("Table {seq}")),
        caption,
        headers,
        rows,
        raw_html: None,
    };
    table.raw_html = Some(render_canonical_table_html(&table));
    Some(table)
}

fn extract_html_figure(el: ElementRef<'_>, seq: usize) -> Option<CanonicalFigure> {
    let id = el
        .value()
        .attr("id")
        .map(String::from)
        .unwrap_or_else(|| format!("fig_{seq}"));
    let caption = Selector::parse("figcaption")
        .ok()
        .and_then(|s| el.select(&s).next())
        .map(|c| collapse_ws(&c.text().collect::<Vec<_>>().join(" ")))
        .filter(|s| !s.is_empty());
    let graphic_href = Selector::parse("img")
        .ok()
        .and_then(|s| el.select(&s).next())
        .and_then(|img| img.value().attr("src"))
        .map(String::from);
    if caption.is_none() && graphic_href.is_none() {
        return None;
    }
    Some(CanonicalFigure {
        id,
        label: Some(format!("Figure {seq}")),
        caption,
        graphic_href,
    })
}

fn extract_html_references(el: ElementRef<'_>, refs: &mut Vec<CanonicalReference>) {
    let Ok(li_sel) = Selector::parse("li, .reference-item, p.ref") else {
        return;
    };
    for (idx, item) in el.select(&li_sel).enumerate() {
        let text = collapse_ws(&item.text().collect::<Vec<_>>().join(" "));
        if text.len() < 12 {
            continue;
        }
        let doi = extract_doi_from_text(&text);
        let year = extract_year_from_str(&text).map(|y| y.to_string());
        refs.push(CanonicalReference {
            id: format!("ref_{}", refs.len() + 1),
            citation_number: Some(format!("{}", idx + 1)),
            text,
            doi,
            pmid: None,
            year,
        });
    }
}

// ---------------------------------------------------------------------------
// Shared utilities
// ---------------------------------------------------------------------------

fn render_md_section(out: &mut String, sec: &CanonicalSection) {
    let hashes = "#".repeat((sec.level as usize + 1).clamp(2, 6));
    let _ = writeln!(out, "{hashes} {}\n", sec.heading.trim());
    if sec.content_order.is_empty() {
        for p in &sec.paragraphs {
            let _ = writeln!(out, "{}\n", p.text.trim());
        }
        for sub in &sec.subsections {
            render_md_section(out, sub);
        }
    } else {
        for item in &sec.content_order {
            match *item {
                SectionItem::Paragraph(i) => {
                    if let Some(p) = sec.paragraphs.get(i) {
                        let _ = writeln!(out, "{}\n", p.text.trim());
                    }
                }
                SectionItem::Subsection(i) => {
                    if let Some(sub) = sec.subsections.get(i) {
                        render_md_section(out, sub);
                    }
                }
            }
        }
    }
}

fn render_md_table(out: &mut String, tbl: &CanonicalTable) {
    let cols = tbl
        .headers
        .len()
        .max(tbl.rows.iter().map(|r| r.len()).max().unwrap_or(0));
    if cols == 0 {
        return;
    }
    let headers: Vec<String> = if tbl.headers.is_empty() {
        (1..=cols).map(|i| format!("Col {i}")).collect()
    } else {
        let mut h = tbl.headers.clone();
        h.resize(cols, String::new());
        h
    };
    let _ = writeln!(out, "| {} |", headers.join(" | "));
    let sep: Vec<&str> = vec!["---"; cols];
    let _ = writeln!(out, "| {} |", sep.join(" | "));
    for row in &tbl.rows {
        let mut r = row.clone();
        r.resize(cols, String::new());
        let escaped: Vec<String> = r.into_iter().map(|c| c.replace('|', "\\|")).collect();
        let _ = writeln!(out, "| {} |", escaped.join(" | "));
    }
}

fn render_canonical_table_html(tbl: &CanonicalTable) -> String {
    let mut s = String::from("<table>");
    if !tbl.headers.is_empty() {
        s.push_str("<thead><tr>");
        for h in &tbl.headers {
            let _ = write!(s, "<th>{}</th>", escape_html(h));
        }
        s.push_str("</tr></thead>");
    }
    if !tbl.rows.is_empty() {
        s.push_str("<tbody>");
        for row in &tbl.rows {
            s.push_str("<tr>");
            for cell in row {
                let _ = write!(s, "<td>{}</td>", escape_html(cell));
            }
            s.push_str("</tr>");
        }
        s.push_str("</tbody>");
    }
    s.push_str("</table>");
    s
}

fn fit_pdf_text_boundary(s: &str, max_pts: f32, size: f32, is_bold: bool) -> String {
    if estimate_pdf_text_width(s, size, is_bold, false) <= max_pts {
        return s.to_string();
    }
    let ellipsis_w = estimate_pdf_text_width("...", size, is_bold, false);
    let budget = (max_pts - ellipsis_w).max(24.0);
    let mut best_end = 0usize;
    let mut last_boundary = 0usize;
    let mut width = 0.0f32;
    for (idx, ch) in s.char_indices() {
        let cw = estimate_pdf_char_width(ch, size, is_bold, false);
        if width + cw > budget {
            break;
        }
        width += cw;
        let end = idx + ch.len_utf8();
        best_end = end;
        if ch == ' ' || ch == '|' {
            last_boundary = idx;
        }
    }
    let cut = if last_boundary > 0 {
        last_boundary
    } else {
        best_end
    };
    format!("{}...", s[..cut].trim_end())
}

fn is_paywall_or_nav_boilerplate(lower: &str) -> bool {
    [
        "purchase the article",
        "purchase this article",
        "purchase options",
        "access this article for",
        "buy this article",
        "rent this article",
        "sign in to view full text",
        "institutional login required",
        "archive browser",
    ]
    .iter()
    .any(|m| lower.contains(m))
}

fn safe_figure_href(href: &str) -> bool {
    let href = href.trim();
    let lower = href.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        return true;
    }
    !href.is_empty()
        && !href.starts_with('/')
        && !href.contains('\\')
        && !href.split('/').any(|part| part == "..")
        && Path::new(href).is_file()
}

fn render_html_numbered_section_editorial(
    out: &mut String,
    sec: &CanonicalSection,
    prefix: &str,
    lead_marked: &mut bool,
) {
    let lvl = (sec.level as usize + 1).clamp(2, 6);
    let heading_text = if starts_with_section_number(&sec.heading) {
        sec.heading.clone()
    } else {
        format!("{prefix}. {}", sec.heading)
    };
    let _ = writeln!(out, "<h{lvl}>{}</h{lvl}>", escape_html(&heading_text));
    let render_paragraph = |out: &mut String, p: &CanonicalParagraph, lead_marked: &mut bool| {
        if !*lead_marked && sec.level == 1 && p.text.len() > 40 {
            *lead_marked = true;
            let _ = writeln!(out, "<p class=\"lead-para\">{}</p>", escape_html(&p.text));
        } else {
            let _ = writeln!(out, "<p>{}</p>", escape_html(&p.text));
        }
    };
    if sec.content_order.is_empty() {
        for p in &sec.paragraphs {
            render_paragraph(out, p, lead_marked);
        }
        for (idx, sub) in sec.subsections.iter().enumerate() {
            render_html_numbered_section_editorial(
                out,
                sub,
                &format!("{prefix}.{}", idx + 1),
                lead_marked,
            );
        }
    } else {
        for item in &sec.content_order {
            match *item {
                SectionItem::Paragraph(i) => {
                    if let Some(p) = sec.paragraphs.get(i) {
                        render_paragraph(out, p, lead_marked);
                    }
                }
                SectionItem::Subsection(i) => {
                    if let Some(sub) = sec.subsections.get(i) {
                        render_html_numbered_section_editorial(
                            out,
                            sub,
                            &format!("{prefix}.{}", i + 1),
                            lead_marked,
                        );
                    }
                }
            }
        }
    }
}

fn estimate_pdf_char_width(ch: char, size: f32, is_bold: bool, is_mono: bool) -> f32 {
    if is_mono {
        return size * 0.60;
    }
    let factor = match ch {
        'i' | 'l' | 'I' | 'j' | '.' | ',' | ':' | ';' | '!' | '\'' | '|' | '`' | '\u{00B7}' => 0.28,
        'f' | 'r' | 't' | '(' | ')' | '[' | ']' | '-' | '/' | ' ' => 0.34,
        'm' | 'w' | 'M' | 'W' | '@' | '%' | '&' => 0.84,
        'A'..='Z' => 0.68,
        '0'..='9' => 0.60,
        _ => 0.50,
    };
    let bold_scale = if is_bold { 1.08 } else { 1.0 };
    size * factor * bold_scale
}

fn estimate_pdf_text_width(s: &str, size: f32, is_bold: bool, is_mono: bool) -> f32 {
    s.chars()
        .map(|c| estimate_pdf_char_width(c, size, is_bold, is_mono))
        .sum()
}

fn wrap_words_by_pts(
    s: &str,
    max_pts: f32,
    size: f32,
    is_bold: bool,
    is_mono: bool,
) -> Vec<String> {
    if s.is_empty() {
        return Vec::new();
    }
    let space_w = estimate_pdf_char_width(' ', size, is_bold, is_mono);
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut cur_w = 0.0f32;
    for word in s.split_whitespace() {
        let word_w = estimate_pdf_text_width(word, size, is_bold, is_mono);
        if current.is_empty() {
            if word_w <= max_pts {
                current.push_str(word);
                cur_w = word_w;
            } else {
                let mut chunk = String::new();
                let mut cw = 0.0f32;
                for ch in word.chars() {
                    let ch_w = estimate_pdf_char_width(ch, size, is_bold, is_mono);
                    if !chunk.is_empty() && cw + ch_w > max_pts {
                        lines.push(std::mem::take(&mut chunk));
                        cw = 0.0;
                    }
                    chunk.push(ch);
                    cw += ch_w;
                }
                current = chunk;
                cur_w = cw;
            }
        } else if cur_w + space_w + word_w <= max_pts {
            current.push(' ');
            current.push_str(word);
            cur_w += space_w + word_w;
        } else {
            lines.push(std::mem::take(&mut current));
            if word_w <= max_pts {
                current.push_str(word);
                cur_w = word_w;
            } else {
                let mut chunk = String::new();
                let mut cw = 0.0f32;
                for ch in word.chars() {
                    let ch_w = estimate_pdf_char_width(ch, size, is_bold, is_mono);
                    if !chunk.is_empty() && cw + ch_w > max_pts {
                        lines.push(std::mem::take(&mut chunk));
                        cw = 0.0;
                    }
                    chunk.push(ch);
                    cw += ch_w;
                }
                current = chunk;
                cur_w = cw;
            }
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

fn starts_with_section_number(heading: &str) -> bool {
    let trimmed = heading.trim_start();
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_digit()
        && trimmed
            .split_whitespace()
            .next()
            .is_some_and(|tok| tok.chars().all(|c| c.is_ascii_digit() || c == '.'))
}

fn suggested_journal_pdf_filename(canonical: &CanonicalFulltext) -> String {
    let paper = PaperRef {
        doi: canonical.doi.clone(),
        pmid: canonical.pmid.clone(),
        pmcid: canonical.pmcid.clone(),
        arxiv_id: canonical.arxiv_id.clone(),
        title: Some(canonical.title.clone()),
        year: canonical.year,
        input: None,
    };
    format!("{}.rendered.pdf", paper.safe_filename())
}

fn yaml_quote(s: &str) -> String {
    let clean = s.replace(['\r', '\n'], " ");
    format!("\"{}\"", clean.replace('\\', "\\\\").replace('"', "\\\""))
}

fn yaml_unquote(s: &str) -> String {
    let t = s.trim();
    if (t.starts_with('"') && t.ends_with('"') && t.len() >= 2)
        || (t.starts_with('\'') && t.ends_with('\'') && t.len() >= 2)
    {
        t[1..t.len() - 1]
            .replace("\\\"", "\"")
            .replace("\\\\", "\\")
    } else {
        t.to_string()
    }
}

struct FrontmatterMap {
    scalars: HashMap<String, String>,
    lists: HashMap<String, Vec<String>>,
}

impl FrontmatterMap {
    fn scalar(&self, key: &str) -> Option<String> {
        self.scalars.get(key).cloned().filter(|s| !s.is_empty())
    }

    fn list(&self, key: &str) -> Vec<String> {
        self.lists.get(key).cloned().unwrap_or_default()
    }
}

fn split_yaml_frontmatter(input: &str) -> (FrontmatterMap, &str) {
    let mut map = FrontmatterMap {
        scalars: HashMap::new(),
        lists: HashMap::new(),
    };
    let Some(after_open) = input
        .strip_prefix("---\r\n")
        .or_else(|| input.strip_prefix("---\n"))
    else {
        return (map, input);
    };
    let mut end_offset = None;
    let mut body_start = None;
    let mut pos = 0usize;
    for line in after_open.split_inclusive('\n') {
        let stripped = line.trim_end_matches(['\r', '\n']);
        if stripped == "---" {
            end_offset = Some(pos);
            body_start = Some(pos + line.len());
            break;
        }
        pos += line.len();
    }
    let (Some(fm_end), Some(b_start)) = (end_offset, body_start) else {
        return (map, input);
    };
    let fm_text = &after_open[..fm_end];
    let mut current_list_key: Option<String> = None;
    for line in fm_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(item) = trimmed.strip_prefix("- ") {
            if let Some(k) = &current_list_key {
                let val = yaml_unquote(item);
                if !val.is_empty() {
                    map.lists.entry(k.clone()).or_default().push(val);
                }
            }
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if val.is_empty() {
                current_list_key = Some(key);
            } else if val.starts_with('[') && val.ends_with(']') {
                current_list_key = None;
                let items: Vec<String> = val[1..val.len() - 1]
                    .split(',')
                    .map(yaml_unquote)
                    .filter(|s| !s.is_empty())
                    .collect();
                map.lists.insert(key, items);
            } else {
                current_list_key = None;
                map.scalars.insert(key, yaml_unquote(val));
            }
        }
    }
    (map, &after_open[b_start..])
}

struct ParsedGfmTable {
    headers: Vec<String>,
    rows: Vec<Vec<String>>,
}

fn parse_gfm_table(lines: &[&str]) -> Option<ParsedGfmTable> {
    if lines.len() < 2 {
        return None;
    }
    let split_row = |line: &str| -> Vec<String> {
        let inner = line.trim().trim_start_matches('|').trim_end_matches('|');
        inner
            .split('|')
            .map(|c| collapse_ws(&c.replace("\\|", "|")))
            .collect()
    };
    let is_sep = |line: &str| -> bool {
        let cells = split_row(line);
        !cells.is_empty()
            && cells
                .iter()
                .all(|c| !c.is_empty() && c.chars().all(|ch| ch == '-' || ch == ':' || ch == ' '))
    };
    let headers = split_row(lines[0]);
    let start_row = if is_sep(lines[1]) { 2 } else { 1 };
    let mut rows = Vec::new();
    for line in &lines[start_row..] {
        if is_sep(line) {
            continue;
        }
        let cells = split_row(line);
        if !cells.is_empty() {
            rows.push(cells);
        }
    }
    Some(ParsedGfmTable { headers, rows })
}

fn split_leading_ref_number(line: &str) -> (Option<String>, String) {
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some(close) = rest.find(']') {
            let num = rest[..close].trim();
            if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) {
                return (
                    Some(format!("[{num}]")),
                    rest[close + 1..].trim().to_string(),
                );
            }
        }
    }
    if let Some(dot) = trimmed.find(". ") {
        let num = &trimmed[..dot];
        if !num.is_empty() && num.len() <= 4 && num.chars().all(|c| c.is_ascii_digit()) {
            return (Some(num.to_string()), trimmed[dot + 2..].trim().to_string());
        }
    }
    (None, trimmed.to_string())
}

fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_ws = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_ws && !out.is_empty() {
                out.push(' ');
            }
            prev_ws = true;
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out.trim().to_string()
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn sanitize_pdf_winansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\u{2018}' | '\u{2019}' => out.push('\''),
            '\u{201C}' | '\u{201D}' => out.push('"'),
            '\u{2013}' | '\u{2014}' | '\u{2212}' => out.push('-'),
            '\u{00A0}' => out.push(' '),
            '\u{2022}' => out.push('*'),
            '\u{2026}' => out.push_str("..."),
            '\u{2264}' => out.push_str("<="),
            '\u{2265}' => out.push_str(">="),
            '\u{00B1}' => out.push_str("+/-"),
            '\u{00D7}' => out.push('x'),
            '\u{03B1}' => out.push_str("alpha"),
            '\u{03B2}' => out.push_str("beta"),
            '\u{03B3}' => out.push_str("gamma"),
            '\u{03B4}' => out.push_str("delta"),
            '\u{03B5}' | '\u{03F5}' => out.push_str("epsilon"),
            '\u{03B6}' => out.push_str("zeta"),
            '\u{03B7}' => out.push_str("eta"),
            '\u{03B8}' | '\u{03D1}' => out.push_str("theta"),
            '\u{03B9}' => out.push_str("iota"),
            '\u{03BA}' => out.push_str("kappa"),
            '\u{03BB}' => out.push_str("lambda"),
            '\u{03BC}' | '\u{00B5}' => out.push('u'),
            '\u{03BD}' => out.push_str("nu"),
            '\u{03BE}' => out.push_str("xi"),
            '\u{03BF}' => out.push_str("omicron"),
            '\u{03C0}' => out.push_str("pi"),
            '\u{03C1}' => out.push_str("rho"),
            '\u{03C3}' | '\u{03C2}' => out.push_str("sigma"),
            '\u{03C4}' => out.push_str("tau"),
            '\u{03C5}' => out.push_str("upsilon"),
            '\u{03C6}' | '\u{03D5}' => out.push_str("phi"),
            '\u{03C7}' => out.push_str("chi"),
            '\u{03C8}' => out.push_str("psi"),
            '\u{03C9}' => out.push_str("omega"),
            '\u{0391}' => out.push_str("Alpha"),
            '\u{0392}' => out.push_str("Beta"),
            '\u{0393}' => out.push_str("Gamma"),
            '\u{0394}' => out.push_str("Delta"),
            '\u{0398}' => out.push_str("Theta"),
            '\u{039B}' => out.push_str("Lambda"),
            '\u{039E}' => out.push_str("Xi"),
            '\u{03A0}' => out.push_str("Pi"),
            '\u{03A3}' => out.push_str("Sigma"),
            '\u{03A6}' => out.push_str("Phi"),
            '\u{03A8}' => out.push_str("Psi"),
            '\u{03A9}' => out.push_str("Omega"),
            '\u{2248}' => out.push_str("~="),
            '\u{221E}' => out.push_str("infinity"),
            '\u{2192}' => out.push_str("->"),
            '\u{00B0}' => out.push_str(" degrees"),
            '\n' | '\r' | '\t' => out.push(' '),
            c if c.is_ascii() && !c.is_ascii_control() => out.push(c),
            c if (c as u32) <= 0xFF && !c.is_control() => out.push(c),
            _ => out.push('?'),
        }
    }
    collapse_ws(&out)
}

fn escape_pdf_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '(' => out.push_str("\\("),
            ')' => out.push_str("\\)"),
            c => out.push(c),
        }
    }
    out
}

fn format_as_str(format: Format) -> &'static str {
    match format {
        Format::Pdf => "pdf",
        Format::JatsXml => "jats_xml",
        Format::Html => "html",
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!(
        "{}.tmp",
        path.extension().and_then(|e| e.to_str()).unwrap_or("bin")
    ));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn default_synthesized_pdf_path(artifact_path: &Path) -> PathBuf {
    let stem = artifact_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("paper");
    artifact_path.with_file_name(format!("{stem}.rendered.pdf"))
}

fn build_provenance_note(format: Format, doi: Option<&str>, pmcid: Option<&str>) -> String {
    let src = match format {
        Format::JatsXml => "Synthesized from verified JATS XML",
        Format::Html => "Synthesized from verified Publisher HTML",
        Format::Pdf => "Extracted from native Publisher PDF",
    };
    let mut parts = vec![src.to_string()];
    if let Some(d) = doi {
        parts.push(format!("DOI: {d}"));
    }
    if let Some(p) = pmcid {
        parts.push(format!("PMCID: {p}"));
    }
    parts.join(" | ")
}

fn fallback_title(expected: Option<&PaperRef>) -> String {
    expected
        .and_then(|p| {
            p.title
                .clone()
                .or_else(|| p.doi.clone())
                .or_else(|| p.pmcid.clone())
        })
        .unwrap_or_else(|| "Untitled Research Article".into())
}

fn merged_verify_ref(expected: Option<&PaperRef>, canonical: &CanonicalFulltext) -> PaperRef {
    let mut r = expected.cloned().unwrap_or_default();
    if r.title.is_none() && !canonical.title.trim().is_empty() {
        r.title = Some(canonical.title.clone());
    }
    if r.doi.is_none() {
        r.doi = canonical.doi.clone();
    }
    if r.pmid.is_none() {
        r.pmid = canonical.pmid.clone();
    }
    if r.pmcid.is_none() {
        r.pmcid = canonical.pmcid.clone();
    }
    r
}

fn paper_ref_from_result(result: &PaperResult) -> PaperRef {
    PaperRef {
        doi: result.doi.clone(),
        pmid: result.pmid.clone(),
        pmcid: result.pmcid.clone(),
        arxiv_id: result.arxiv_id.clone(),
        title: None,
        year: None,
        input: result.input.clone(),
    }
}

fn file_stem_or_key(path: &Path, expected: &PaperRef) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| expected.safe_filename())
}

fn classify_heading_type(heading: &str) -> Option<String> {
    let lower = heading.to_ascii_lowercase();
    if lower.contains("abstract") {
        Some("abstract".into())
    } else if lower.contains("introduction") || lower.contains("background") {
        Some("intro".into())
    } else if lower.contains("method") || lower.contains("material") {
        Some("methods".into())
    } else if lower.contains("result") {
        Some("results".into())
    } else if lower.contains("discussion") {
        Some("discussion".into())
    } else if lower.contains("conclusion") {
        Some("conclusions".into())
    } else if lower.contains("reference") {
        Some("references".into())
    } else {
        None
    }
}

fn normalize_doi_candidate(raw: &str) -> Option<String> {
    let trimmed = raw
        .trim()
        .strip_prefix("https://doi.org/")
        .or_else(|| raw.trim().strip_prefix("http://doi.org/"))
        .or_else(|| raw.trim().strip_prefix("doi:"))
        .or_else(|| raw.trim().strip_prefix("DOI:"))
        .unwrap_or(raw.trim())
        .trim();
    if trimmed.starts_with("10.") && trimmed.contains('/') {
        Some(trimmed.to_ascii_lowercase())
    } else {
        None
    }
}

fn extract_doi_from_text(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let idx = lower.find("10.")?;
    let slice = &text[idx..];
    let candidate: String = slice
        .chars()
        .take_while(|c| !c.is_whitespace() && *c != '<' && *c != '>')
        .collect();
    let clean = candidate.trim_end_matches(['.', ',', ';', ')', ']']);
    if clean.starts_with("10.") && clean.contains('/') && clean.len() >= 7 {
        Some(clean.to_ascii_lowercase())
    } else {
        None
    }
}

fn extract_year_from_str(s: &str) -> Option<u16> {
    for tok in s.split(|c: char| !c.is_ascii_digit()) {
        if tok.len() == 4 {
            if let Ok(y) = tok.parse::<u16>() {
                if (1900..=2100).contains(&y) {
                    return Some(y);
                }
            }
        }
    }
    None
}

fn extract_pdf_info_string(doc: &Document, key: &[u8]) -> Option<String> {
    let info_ref = doc.trailer.get(b"Info").ok()?.as_reference().ok()?;
    let Object::Dictionary(dict) = doc.get_object(info_ref).ok()? else {
        return None;
    };
    let obj = dict.get(key).ok()?;
    match obj {
        Object::String(bytes, _) => Some(String::from_utf8_lossy(bytes).trim().to_string()),
        _ => None,
    }
}

fn split_pdf_page_paragraphs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut buf = String::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !buf.is_empty() {
                out.push(collapse_ws(&buf));
                buf.clear();
            }
        } else {
            if !buf.is_empty() {
                buf.push(' ');
            }
            buf.push_str(trimmed);
        }
    }
    if !buf.is_empty() {
        out.push(collapse_ws(&buf));
    }
    out
}

/// Discover sibling supplementary material files sharing the primary artifact's stem.
pub fn discover_sibling_si(primary_path: &Path) -> Vec<PathBuf> {
    let Some(parent) = primary_path.parent() else {
        return Vec::new();
    };
    let Some(stem) = primary_path.file_stem().and_then(|s| s.to_str()) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        if p == primary_path || !p.is_file() {
            continue;
        }
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if name.starts_with(stem)
            && (lower.contains("_si")
                || lower.contains("-si")
                || lower.contains("supp")
                || lower.contains("_appendix"))
        {
            out.push(p);
        }
    }
    out.sort();
    out
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{Artifact, OutcomeStatus, ProviderId};
    use tempfile::tempdir;

    const SAMPLE_JATS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE article PUBLIC "-//NLM//DTD JATS (Z39.96) Journal Archiving and Interchange DTD v1.2//EN" "JATS-archivearticle1.dtd">
<article xmlns:xlink="http://www.w3.org/1999/xlink">
  <front>
    <journal-meta>
      <journal-title-group>
        <journal-title>Radiology &amp; AI</journal-title>
      </journal-title-group>
    </journal-meta>
    <article-meta>
      <article-id pub-id-type="doi">10.1148/ryai.20250123</article-id>
      <article-id pub-id-type="pmc">PMC11998877</article-id>
      <title-group>
        <article-title>Deep Learning Assessment of Meniscal Tears on Knee MRI</article-title>
      </title-group>
      <contrib-group>
        <contrib contrib-type="author">
          <name><surname>Zhang</surname><given-names>Wei</given-names></name>
          <contrib-id contrib-id-type="orcid">0000-0001-2345-6789</contrib-id>
          <xref ref-type="aff" rid="aff1">1</xref>
        </contrib>
        <contrib contrib-type="author">
          <name><surname>Chen</surname><given-names>Li</given-names></name>
        </contrib>
      </contrib-group>
      <aff id="aff1">Zhejiang University School of Medicine</aff>
      <pub-date pub-type="epub"><year>2025</year></pub-date>
      <abstract>
        <sec><title>Purpose</title><p>To evaluate diagnostic accuracy across multi-center knee MRI cohorts.</p></sec>
        <sec><title>Results</title><p>Pooled sensitivity reached 94.2% with specificity 91.5%.</p></sec>
      </abstract>
      <kwd-group><kwd>Knee MRI</kwd><kwd>Meniscus</kwd></kwd-group>
    </article-meta>
  </front>
  <body>
    <sec id="s1" sec-type="intro">
      <title>Introduction</title>
      <p>Meniscal injury diagnosis relies heavily on sagittal and coronal proton-density MRI sequences.</p>
      <list list-type="order"><list-item><p>First screening step.</p></list-item><list-item><p>Second screening step.</p></list-item></list>
      <disp-formula><tex-math>R = 2</tex-math></disp-formula>
      <sec id="s1-1">
        <title>Clinical Motivation</title>
        <p>Automated triage reduces reading delays across community radiology practices.</p>
      </sec>
      <p>Follow-up after subsection.</p>
    </sec>
    <sec id="s2" sec-type="methods">
      <title>Methods</title>
      <p>We retrospectively collected 1,240 knee MRI studies across three tertiary hospitals.</p>
      <table-wrap id="T1">
        <label>Table 1</label>
        <caption><p>Cohort performance metrics by scanner field strength.</p></caption>
        <table>
          <thead><tr><th>Field</th><th>Sensitivity</th><th>Specificity</th></tr></thead>
          <tbody>
            <tr><td>1.5T</td><td>93.1%</td><td>90.8%</td></tr>
            <tr><td>3.0T</td><td>95.4%</td><td>92.3%</td></tr>
          </tbody>
        </table>
      </table-wrap>
      <fig id="F1">
        <label>Figure 1</label>
        <caption><p>Receiver operating characteristic curve on external test set.</p></caption>
        <graphic xlink:href="fig1.jpg"/>
      </fig>
    </sec>
  </body>
  <back>
    <ref-list>
      <ref id="R1">
        <label>1</label>
        <mixed-citation>Bien N, et al. Deep-learning-assisted diagnosis for knee magnetic resonance imaging. PLoS Med. 2018. <pub-id pub-id-type="doi">10.1371/journal.pmed.1002699</pub-id></mixed-citation>
      </ref>
    </ref-list>
  </back>
</article>"#;

    fn sample_html() -> String {
        let filler = "Subchondral bone marrow edema and articular cartilage degeneration were scored longitudinally across baseline and 24-month follow-up acquisitions using standardized semi-quantitative grading scales. ".repeat(10);
        format!(
            r#"<!DOCTYPE html>
<html>
<head>
  <title>Cartilage Degeneration After Anterior Cruciate Ligament Reconstruction</title>
  <meta name="citation_title" content="Cartilage Degeneration After Anterior Cruciate Ligament Reconstruction">
  <meta name="citation_doi" content="10.1302/0301-620X.107B3.BJJ-2024-0911">
  <meta name="citation_author" content="Lin, Hao">
  <meta name="citation_author" content="Wang, Mei">
  <meta name="citation_journal_title" content="The Bone &amp; Joint Journal">
  <meta name="citation_publication_date" content="2025/03/01">
</head>
<body>
  <nav>Menu Home Subscribe</nav>
  <article>
    <h1>Cartilage Degeneration After Anterior Cruciate Ligament Reconstruction</h1>
    <div class="abstract">
      <p>Quantitative T2 mapping detects early matrix breakdown prior to radiographic joint space narrowing.</p>
    </div>
    <h2>Introduction</h2>
    <p>Early post-traumatic osteoarthritis remains common within ten years of ACL reconstruction.</p>
    <h2>Methods</h2>
    <p>{filler}</p>
    <table>
      <caption>Baseline cohort characteristics</caption>
      <tr><th>Group</th><th>N</th><th>Mean Age</th></tr>
      <tr><td>ACLR</td><td>120</td><td>27.4</td></tr>
      <tr><td>Control</td><td>60</td><td>26.9</td></tr>
    </table>
    <h2>Results</h2>
    <p>Medial femoral condyle T2 values increased significantly at 24 months (p &lt; 0.001).</p>
    <figure>
      <img src="/img/fig1.png" alt="T2 map"/>
      <figcaption>Sagittal T2 relaxation map showing superficial cartilage elevation.</figcaption>
    </figure>
    <section id="references">
      <h2>References</h2>
      <ol>
        <li>Lohmander LS, et al. The long-term consequence of ACL and meniscus injuries. Am J Sports Med. 2007. 10.1177/0363546507307396</li>
      </ol>
    </section>
  </article>
</body>
</html>"#
        )
    }

    #[test]
    fn jats_xml_extracts_canonical_markdown_blocks_and_valid_searchable_pdf() {
        let paper = PaperRef {
            doi: Some("10.1148/ryai.20250123".into()),
            pmcid: Some("PMC11998877".into()),
            title: Some("Deep Learning Assessment of Meniscal Tears on Knee MRI".into()),
            ..Default::default()
        };
        let canonical = extract_canonical_from_jats(SAMPLE_JATS.as_bytes(), Some(&paper)).unwrap();
        assert_eq!(canonical.source_format, Format::JatsXml);
        assert_eq!(
            canonical.title,
            "Deep Learning Assessment of Meniscal Tears on Knee MRI"
        );
        assert_eq!(canonical.authors.len(), 2);
        assert_eq!(
            canonical.authors[0].affiliation.as_deref(),
            Some("Zhejiang University School of Medicine")
        );
        assert_eq!(canonical.journal.as_deref(), Some("Radiology & AI"));
        assert_eq!(canonical.year, Some(2025));
        assert_eq!(canonical.sections.len(), 2);
        assert_eq!(canonical.sections[0].subsections.len(), 1);
        assert_eq!(canonical.sections[0].content_order.len(), 6);
        assert!(canonical.sections[0].paragraphs[1].text.starts_with("1."));
        assert!(canonical.sections[0].paragraphs[2].text.starts_with("2."));
        assert!(canonical.sections[0].paragraphs[3].text.contains("R = 2"));
        assert_eq!(canonical.tables.len(), 1);
        assert_eq!(canonical.figures.len(), 1);
        assert_eq!(canonical.references.len(), 1);

        let md = render_markdown(&canonical);
        assert!(md.contains("# Deep Learning Assessment of Meniscal Tears on Knee MRI"));
        assert!(md.contains("| Field | Sensitivity | Specificity |"));
        assert!(md.contains("1. First screening step."));
        assert!(md.contains("2. Second screening step."));
        assert!(md.find("First screening step").unwrap() < md.find("Clinical Motivation").unwrap());
        assert!(
            md.find("Clinical Motivation").unwrap()
                < md.find("Follow-up after subsection").unwrap()
        );
        assert!(md.contains("## References"));

        let printable = render_printable_html(&canonical);
        assert!(
            printable.find("First screening step").unwrap()
                < printable.find("Clinical Motivation").unwrap()
        );
        assert!(
            printable.find("Clinical Motivation").unwrap()
                < printable.find("Follow-up after subsection").unwrap()
        );
        assert_eq!(
            sanitize_pdf_winansi("α ≤ β ≥ γ ≈ ∞ → 20°"),
            "alpha <= beta >= gamma ~= infinity -> 20 degrees"
        );

        let blocks = render_paperforge_ocr_blocks_jsonl(&canonical, &paper.key());
        let first_row: serde_json::Value =
            serde_json::from_str(blocks.lines().next().unwrap()).unwrap();
        assert_eq!(first_row["raw_label"], "doc_title");
        assert_eq!(first_row["bbox"][0], 42.84);
        assert_eq!(first_row["page_width"], 612.0);
        assert_eq!(first_row["page_height"], 792.0);
        assert_eq!(first_row["layout"], "synthetic");
        assert!(blocks.contains("\"raw_label\":\"table\""));

        let pdf_bytes = synthesize_pdf_from_canonical(&canonical).unwrap();
        let v = verify::verify_pdf_bytes(&pdf_bytes, &paper);
        assert!(v.ok, "synthesized PDF must pass verify_pdf: {:?}", v);
        assert!(v.has_text);
        assert!(v.pages >= 1);
    }

    #[test]
    fn html_extracts_canonical_markdown_and_valid_searchable_pdf() {
        let html = sample_html();
        let paper = PaperRef {
            doi: Some("10.1302/0301-620x.107b3.bjj-2024-0911".into()),
            title: Some(
                "Cartilage Degeneration After Anterior Cruciate Ligament Reconstruction".into(),
            ),
            ..Default::default()
        };
        assert!(verify::verify_html_bytes(html.as_bytes(), &paper).ok);

        let canonical = extract_canonical_from_html(html.as_bytes(), Some(&paper)).unwrap();
        assert_eq!(canonical.source_format, Format::Html);
        assert_eq!(canonical.authors.len(), 2);
        assert_eq!(
            canonical.journal.as_deref(),
            Some("The Bone & Joint Journal")
        );
        assert_eq!(canonical.year, Some(2025));
        assert!(canonical.abstract_text.is_some());
        assert!(canonical.sections.len() >= 3);
        assert_eq!(canonical.tables.len(), 1);
        assert_eq!(canonical.figures.len(), 1);
        assert_eq!(canonical.references.len(), 1);

        let md = render_markdown(&canonical);
        assert!(md.contains("The Bone & Joint Journal"));
        assert!(md.contains("| Group | N | Mean Age |"));

        let pdf_bytes = synthesize_pdf_from_canonical(&canonical).unwrap();
        let v = verify::verify_pdf_bytes(&pdf_bytes, &paper);
        assert!(v.ok, "HTML-synthesized PDF must pass verify_pdf: {:?}", v);
        assert!(v.has_text);
    }

    #[test]
    fn export_for_paperforge_builds_manifest_v2_and_synthesizes_missing_pdfs() {
        let tmp = tempdir().unwrap();
        let raw_dir = tmp.path().join("downloads");
        std::fs::create_dir_all(&raw_dir).unwrap();

        let xml_path = raw_dir.join("10.1148_ryai.20250123.xml");
        std::fs::write(&xml_path, SAMPLE_JATS.as_bytes()).unwrap();
        let si_path = raw_dir.join("10.1148_ryai.20250123_SI_tables.xlsx");
        std::fs::write(&si_path, b"dummy si bytes").unwrap();

        let html_path = raw_dir.join("10.1302_bjj.html");
        std::fs::write(&html_path, sample_html().as_bytes()).unwrap();

        let results = vec![
            PaperResult {
                schema: 1,
                doi: Some("10.1148/ryai.20250123".into()),
                pmcid: Some("PMC11998877".into()),
                status: OutcomeStatus::FetchedOa,
                source: Some(ProviderId::NcbiPmc),
                artifact: Some(Artifact {
                    path: xml_path,
                    sha256: sha256_hex(SAMPLE_JATS.as_bytes()),
                    bytes: SAMPLE_JATS.len() as u64,
                    format: Format::JatsXml,
                    version: None,
                    source: ProviderId::NcbiPmc,
                    verification: Verification {
                        ok: true,
                        reason: "JATS XML body present".into(),
                        pages: 0,
                        title_match: Some(true),
                        has_text: true,
                    },
                }),
                ..Default::default()
            },
            PaperResult {
                schema: 1,
                doi: Some("10.1302/0301-620x.107b3.bjj-2024-0911".into()),
                status: OutcomeStatus::FetchedInstitution,
                source: Some(ProviderId::Institution),
                artifact: Some(Artifact {
                    path: html_path.clone(),
                    sha256: sha256_hex(sample_html().as_bytes()),
                    bytes: sample_html().len() as u64,
                    format: Format::Html,
                    version: None,
                    source: ProviderId::Institution,
                    verification: Verification {
                        ok: true,
                        reason: "HTML article title match".into(),
                        pages: 0,
                        title_match: Some(true),
                        has_text: true,
                    },
                }),
                ..Default::default()
            },
            PaperResult {
                schema: 1,
                doi: Some("10.1000/unsubscribed".into()),
                status: OutcomeStatus::NotEntitled,
                message: Some("No institutional subscription".into()),
                ..Default::default()
            },
        ];

        let bundle_dir = tmp.path().join("paperforge-bundle");
        let bundle = export_for_paperforge(&results, &bundle_dir).unwrap();
        assert_eq!(bundle.schema, EXPORT_BUNDLE_SCHEMA);
        assert_eq!(bundle.count, 2);
        assert_eq!(bundle.ready_count, 2);
        assert_eq!(bundle.synthesized_pdf_count, 2);
        assert_eq!(bundle.skipped.len(), 1);
        assert!(bundle.manifest_path.is_file());

        let item0 = &bundle.items[0];
        assert_eq!(item0.original_format, Format::JatsXml);
        assert_eq!(item0.pdf_origin, PdfOrigin::SynthesizedFromJatsXml);
        assert_eq!(item0.pdf_engine, PdfSynthEngine::LopdfPureRust);
        assert!(item0.pdf_path.is_file());
        assert!(item0
            .pdf_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(".rendered.pdf"));
        assert!(item0.zotero_attach_path.is_file());
        assert!(item0.canonical_json_path.as_ref().unwrap().is_file());
        assert!(item0.fulltext_md_path.as_ref().unwrap().is_file());
        assert!(item0.blocks_raw_jsonl_path.as_ref().unwrap().is_file());
        assert_eq!(item0.supplementary_files.len(), 1);
        assert!(item0.ocr_bypass_recommended);
        assert!(item0.paperforge_ready);

        // Verify synthesized PDF on disk directly with verify::verify_pdf
        let check0 = verify::verify_pdf(
            &item0.pdf_path,
            &PaperRef {
                doi: item0.doi.clone(),
                title: item0.title.clone(),
                ..Default::default()
            },
        );
        assert!(
            check0.ok,
            "on-disk JATS PDF verification failed: {:?}",
            check0
        );

        let item1 = &bundle.items[1];
        assert_eq!(item1.original_format, Format::Html);
        assert_eq!(item1.pdf_origin, PdfOrigin::SynthesizedFromHtml);
        let check1 = verify::verify_pdf(
            &item1.pdf_path,
            &PaperRef {
                doi: item1.doi.clone(),
                title: item1.title.clone(),
                ..Default::default()
            },
        );
        assert!(
            check1.ok,
            "on-disk HTML PDF verification failed: {:?}",
            check1
        );

        // Verify FormatAdaptationInfo projection matches PaperResult::format_info
        let info = item0.to_format_adaptation_info();
        assert_eq!(
            info.pdf_origin.as_deref(),
            Some("synthesized_from_jats_xml")
        );
        assert!(info.paperforge_ready);
        assert_eq!(info.si_paths.len(), 1);

        // Verify native PDF extraction round-trip (`extract_canonical_from_pdf`, --md)
        let extracted_back = extract_canonical_from_pdf(&item0.pdf_path, None).unwrap();
        assert_eq!(extracted_back.source_format, Format::Pdf);
        assert!(!extracted_back.sections.is_empty());
    }

    #[test]
    fn publisher_html_json_ld_latex_and_noise_stripping() {
        let sd_html = r#"<!DOCTYPE html>
<html>
<head>
  <link rel="canonical" href="https://www.sciencedirect.com/science/article/pii/S0720048X2500001X"/>
  <script type="application/ld+json">
  {
    "@context": "https://schema.org",
    "@type": "ScholarlyArticle",
    "headline": "Automated Quantitative Knee Cartilage T2 Mapping",
    "identifier": "10.1016/j.ejrad.2025.111222",
    "datePublished": "2025-02-14",
    "isPartOf": {"@type": "Periodical", "name": "European Journal of Radiology"},
    "author": [{"@type": "Person", "name": "Wang, Bo", "affiliation": {"name": "ZJU"}}],
    "keywords": ["Knee MRI", "T2 Mapping"]
  }
  </script>
</head>
<body>
  <div class="elsevier-banner">Institutional banner noise</div>
  <div id="body">
    <div id="abstracts"><div class="abstract"><p>Quantitative T2 relaxation mapping improves reproducibility in multicenter trials.</p></div></div>
    <h2>Methods</h2>
    <p>Relaxation rate follows <script type="math/tex">R_2 = 1 / T_2</script> across all echo times.</p>
    <div class="referencedby">Should be stripped as noise</div>
  </div>
</body>
</html>"#;
        let canonical = extract_canonical_from_html_with_url(
            sd_html.as_bytes(),
            None,
            Some("https://www.sciencedirect.com/science/article/pii/S0720048X2500001X"),
        )
        .unwrap();
        assert_eq!(
            canonical.title,
            "Automated Quantitative Knee Cartilage T2 Mapping"
        );
        assert_eq!(
            canonical.doi.as_deref(),
            Some("10.1016/j.ejrad.2025.111222")
        );
        assert_eq!(
            canonical.journal.as_deref(),
            Some("European Journal of Radiology")
        );
        assert_eq!(canonical.year, Some(2025));
        assert_eq!(canonical.authors.len(), 1);
        assert_eq!(canonical.authors[0].affiliation.as_deref(), Some("ZJU"));
        assert!(canonical.sections[0].paragraphs[0]
            .text
            .contains("$R_2 = 1 / T_2$"));
        let md = render_markdown(&canonical);
        assert!(!md.contains("Should be stripped as noise"));
        assert!(!md.contains("Institutional banner noise"));
    }

    #[test]
    fn clipper_markdown_roundtrip_and_blocks_symmetry() {
        let paper = PaperRef {
            doi: Some("10.1148/ryai.20250123".into()),
            pmcid: Some("PMC11998877".into()),
            title: Some("Deep Learning Assessment of Meniscal Tears on Knee MRI".into()),
            ..Default::default()
        };
        let canonical = extract_canonical_from_jats(SAMPLE_JATS.as_bytes(), Some(&paper)).unwrap();
        let clipper_md = render_clipper_markdown(
            &canonical,
            Some("https://pmc.ncbi.nlm.nih.gov/articles/PMC11998877/"),
        );
        assert!(clipper_md.starts_with("---\n"));
        assert!(clipper_md.contains("doi: \"10.1148/ryai.20250123\""));
        assert!(clipper_md.contains("authors:\n  - \"Wei Zhang\""));

        let parsed = parse_clipper_markdown(&clipper_md, None).unwrap();
        assert_eq!(parsed.title, canonical.title);
        assert_eq!(parsed.doi, canonical.doi);
        assert_eq!(parsed.journal, canonical.journal);
        assert_eq!(parsed.year, canonical.year);
        assert_eq!(parsed.authors.len(), 2);
        assert!(parsed.abstract_text.is_some());
        assert_eq!(parsed.tables.len(), 1);
        assert_eq!(parsed.figures.len(), 1);
        assert_eq!(parsed.references.len(), 1);

        let blocks = render_paperforge_ocr_blocks_jsonl(&parsed, &paper.key());
        assert!(blocks.contains("\"raw_label\":\"doc_title\""));
        assert!(blocks.contains("\"raw_label\":\"table\""));
    }

    #[tokio::test]
    async fn live_render_journal_pdf_bytes_and_to_path_pass_verification() {
        let paper = PaperRef {
            doi: Some("10.1148/ryai.20250123".into()),
            pmcid: Some("PMC11998877".into()),
            title: Some("Deep Learning Assessment of Meniscal Tears on Knee MRI".into()),
            ..Default::default()
        };
        let canonical = extract_canonical_from_jats(SAMPLE_JATS.as_bytes(), Some(&paper)).unwrap();
        let rendered = render_journal_pdf_bytes(&canonical, None).await.unwrap();
        assert_eq!(rendered.engine, PdfSynthEngine::LopdfPureRust);
        assert!(
            rendered.verification.ok,
            "journal PDF verify failed: {:?}",
            rendered.verification
        );
        assert!(rendered.verification.has_text);
        assert!(rendered.filename.ends_with(".rendered.pdf"));

        assert!(crate::domain::looks_like_pdf(&rendered.bytes));

        let printable = render_printable_html(&canonical);
        assert!(printable.contains("class=\"masthead\""));
        let mut with_figure = canonical.clone();
        with_figure.figures[0].graphic_href = Some("https://example.org/figure.png".into());
        assert!(render_printable_html(&with_figure)
            .contains("<img src=\"https://example.org/figure.png\""));
        assert!(printable.contains("class=\"abstract-box\""));
        assert!(printable.contains("class=\"article-columns\""));
        assert!(printable.contains("class=\"table-block\""));
        assert!(printable.contains("class=\"lead-para\""));
        assert!(printable.contains("class=\"colophon\""));
        // CDP headerTemplate/footerTemplate own running chrome; CSS @page must not overlap them
        assert!(!printable.contains("@bottom-left"));
        assert!(!printable.contains("@bottom-right"));

        // Verify full PMCID is preserved intact in Tier B footer (never cut mid-ID)
        let doc = lopdf::Document::load_mem(&rendered.bytes).unwrap();
        let all_pages: Vec<u32> = doc.get_pages().keys().copied().collect();
        let extracted = doc.extract_text(&all_pages).unwrap();
        assert!(
            extracted.contains("PMC11998877"),
            "missing full PMCID in Tier B PDF: {extracted}"
        );

        let tmp = tempdir().unwrap();
        let out_pdf = tmp.path().join("journal_preview.pdf");
        let saved = render_journal_pdf_to_path(&canonical, &out_pdf, None)
            .await
            .unwrap();
        assert!(out_pdf.is_file());
        assert_eq!(saved.sha256, rendered.sha256);
    }

    #[test]
    fn rejects_bone_and_joint_paywall_nav_boilerplate_html() {
        let paywall_html = r#"<!DOCTYPE html>
<html>
<head>
  <meta name="citation_title" content="Total knee arthroplasty outcomes">
  <meta name="citation_doi" content="10.1302/0301-620x.91b12.22370">
</head>
<body>
  <header><nav>Archive Browser | Research methods course</nav></header>
  <div class="bjj-article">
    <div class="abstract"><p>Short abstract teaser only.</p></div>
    <div class="purchase-options">
      <h2>Purchase options</h2>
      <p>Purchase the article. Access this article for 72 hours. £30.00 €35.00 $40.00.</p>
    </div>
  </div>
</body>
</html>"#;
        let err = extract_canonical_from_html_with_url(
            paywall_html.as_bytes(),
            None,
            Some("https://boneandjoint.org.uk/article/10.1302/0301-620X.91B12.22370/pdf"),
        )
        .unwrap_err();
        assert!(
            matches!(err, FetchError::Verification(ref m) if m.contains("paywall/navigation")),
            "expected paywall/navigation rejection, got: {err:?}"
        );
    }
}
