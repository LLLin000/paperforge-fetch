# PaperForge Integration Contract (v2 — Multi-Format Ingestion & PDF Synthesis)

`paperforge-fetch` runs as an independent Rust acquisition engine (`CLI` / `daemon` / `MCP` / `HUD`). It does **not** share a database with PaperForge and never edits Zotero's SQLite database directly.

---

## 1. Verified PaperForge Pipeline Findings (Read-Only Audit)

Audit of the live PaperForge repositories (`paperforge` v2.0.38, `Paperforge-dsh`, `PaperForge-ocr`, and `Paper_ingest`) established the exact attachment & OCR contracts:

1. **Zotero + PaperForge Are PDF-Centric by Default**:
   - `paperforge/adapters/bbt.py` (`pdf_attachments`, `identify_main_pdf`) filters Better BibTeX attachments strictly by `contentType == "application/pdf"` (or `.pdf` extension fallback).
   - `paperforge/pdf_resolver.py` (`resolve_source_pdf`) resolves `storage:KEY/file.pdf`, `attachments:...`, and `[[vault]]` wikilinks, then validates readability by opening the file with `pymupdf.open(...)`. Non-PDF files (`.xml`, `.html`) cannot be picked up by `resolve_source_pdf` or uploaded as Zotero PDF attachments.
2. **PaperForge-ocr Ingestion & Pre-Parsed Bypass (`PaperForge-ocr` + `paperforge/integrations/pfocr/adapter.py`)**:
   - `PaperForge-ocr` exposes a `PreParsedProvider` (`execution_mode = "preparsed_import"`) in `src/paperforge_ocr/providers/preparsed.py`.
   - `PreParsedProvider` directly accepts `blocks.raw.jsonl` rows (`{paper_id, page, block_id, raw_label, raw_order, bbox, text, page_width, page_height, source}`) in `PAGE_NORMALIZED` `[0.0, 1.0]` coordinates using the canonical `raw_label` vocabulary (`doc_title`, `abstract`, `paragraph_title`, `text`, `table_title`, `table`, `figure_title`, `reference_content`), projecting them into:
     - `<ocr_root>/<key>/canonical/blocks.raw.jsonl`
     - `<ocr_root>/<key>/structure/blocks.structured.jsonl`
     - `<ocr_root>/<key>/index/role-index.json` & `structure-tree.json`
     - `<ocr_root>/<key>/fulltext.md` (consumed by `paperforge/memory/chunker.py` & `memory/builder.py` for RAG/vector indexing).
   - `paperforge/worker/ocr.py` (`validate_ocr_meta`) requires `fulltext.md` (>= 500 bytes, with `<!-- page N -->` markers matching `page_count`) and `json/result.json` (>= 1000 bytes).
3. **Why Multi-Format Adaptation Matters**:
   - OA/TDM lanes (`ncbi_pmc`, `europepmc`, Elsevier/Springer TDM, Bone & Joint HTML) frequently return **JATS XML** or **publisher HTML fulltext**, which are **structurally higher fidelity than PDF OCR** (exact headings, DOIs, author affiliations/ORCIDs, tables, captions, and references with zero OCR character errors).
   - `paperforge_fetch::format_adapter` bridges both worlds simultaneously:
     1. Preserves the lossless original (`.xml` / `.html`).
     2. Extracts `canonical.json` (`CanonicalFulltext`), clean GFM `fulltext.md`, and `PaperForge-ocr`-compatible `blocks.raw.jsonl` (enabling **OCR bypass** at higher fidelity than PDF OCR).
     3. **Synthesizes a valid, text-selectable, searchable `.pdf`** so Zotero (`contentType: application/pdf`), `pdf_resolver.py`, `pymupdf`, and PDF-only viewers work seamlessly out of the box.

---

## 2. Build

```bash
cargo build --release
# Optional browser lane + Tier-A high-typography printToPDF (requires local Chrome/Chromium)
cargo build --release --features browser
```

---

## 3. Fetch & Multi-Format Export Commands

### 3.1 Fetch with Auto-PDF Synthesis (`--ensure-pdf`)

```bash
paperforge-fetch fetch \
  --input requests.jsonl \
  --output-dir /path/to/vault/attachments/pending \
  --ensure-pdf \
  --jsonl
```

Optional flags:
- `--ensure-pdf` (or `PAPERFORGE_FETCH_ENSURE_PDF=1`) — when a verified artifact arrives as `jats_xml` or `html`, automatically synthesize a verified searchable `.pdf` + `canonical.json` + `.md` sidecars and populate `format_info`.
- `--md` — also extract text-layer `canonical.json` + `.md` for native publisher PDFs.
- `--browser` — enable real-Chromium fallback & optional Tier-A `Page.printToPDF` synthesis (requires `--features browser`; never solves CAPTCHAs).
- `--zotero-attach` — create a Zotero 10+ parent item and upload the verified artifact in its original format (`application/pdf` for `.pdf`, `text/html` for `.html`/`.htm`, `application/xml` for `.xml`, `text/markdown` for `.md` via `zotero::attach_artifact`) by default; when `--ensure-pdf` is also enabled, attaches the synthesized PDF instead.
- `--render-pdf <file-or-doi> [--out path]` — render a live journal-typeset, selectable PDF on demand (`format_adapter::render_journal_pdf_bytes` / `render_journal_pdf_to_path`).
- `--collection <KEY>` — optional Zotero collection key for `--zotero-attach`.
- `--dry-run` — resolve candidates / channel predictions only; no download/write.

### 3.2 Export a PaperForge Import Bundle (`export-paperforge`)

```bash
paperforge-fetch export-paperforge \
  --input results.jsonl \
  --output-dir /path/to/paperforge-bundle
```

Emits:

```text
<bundle_dir>/
├── paperforge-manifest.v2.json
└── papers/
    └── <safe_stem>/
        ├── source.xml | source.html | source.pdf   # Lossless original artifact
        ├── <safe_stem>.pdf                       # Native or synthesized searchable PDF (zotero_attach_path)
        ├── canonical.json                        # Structured CanonicalFulltext (paperforge.canonical_fulltext.v1)
        ├── fulltext.md                           # Clean GFM Markdown for RAG / notes
        ├── blocks.raw.jsonl                      # PaperForge-ocr PreParsedProvider L1 blocks (OCR bypass!)
        └── supplementary/                        # Discovered sibling *_SI / *_supp files
```

---

## 4. Obsidian Web Clipper Templates & Two-Tier Journal PDF Synthesis (`src/format_adapter.rs`)

### 4.1 Publisher DOM Profiles, JSON-LD & Bidirectional Clipper Markdown

- `extract_canonical_from_html_with_url(bytes, expected, source_url)` applies publisher DOM extraction rules (modeled on `js-c137/Obsidian-Web-Clipper-Templates` for ScienceDirect, Wiley, Springer Nature, BMJ, Oxford Academic, LWW, and Bone & Joint), `application/ld+json` `ScholarlyArticle` metadata, Highwire/DublinCore `<meta>` tags, MathJax/LaTeX equation recovery (`$...$` / `$$...$$`), and publisher chrome/noise stripping.
- `render_clipper_markdown(&CanonicalFulltext, source_url)` and `parse_clipper_markdown(md, expected)` provide symmetric round-trip I/O between Obsidian Web Clipper YAML-frontmatter Markdown notes and `CanonicalFulltext` + `blocks.raw.jsonl`.

### 4.2 Two-Tier Journal-Grade Searchable PDF Synthesis

When `original_format` is `Format::JatsXml` or `Format::Html` (or on demand via `render_journal_pdf_bytes` / `render_journal_pdf_to_path`):

- **Tier A (Optional, `--features browser` + `prefer_browser`)**:
  - Renders `CanonicalFulltext` into a journal-typeset HTML template (`render_printable_html`: masthead, DOI ribbon, author/affiliation bar, shaded Abstract box, numbered sections, booktabs tables, `@page` running headers/footers) and prints via `BrowserManager::print_html_to_pdf` (CDP `Page.printToPDF` with `page.set_content`, zero external network requests).
  - Verified against `verify::verify_pdf_bytes` before acceptance; automatically falls back to Tier B on any failure or when `--features browser` is disabled.
- **Tier B (Always-Available Pure-Rust `lopdf`)**:
  - `synthesize_pdf_from_canonical(&CanonicalFulltext)` generates a multi-page, 100% text-selectable & editable vector PDF (`Times-Roman`/`Times-Bold`/`Helvetica`/`Helvetica-Bold`/`Helvetica-Oblique`/`Courier` with `WinAnsiEncoding` sanitization) embedding:
    - Journal masthead & DOI ribbon (`"Synthesized from verified JATS XML"` / `"Synthesized from verified Publisher HTML"`)
    - `/Info` dictionary (`/Title`, `/Author`, `/Subject` DOI, `/Creator`, `/Producer`)
    - Title, authors, affiliations, journal/year/DOI metadata, shaded Abstract callout box, numbered sections, booktabs tables, figure captions, and references
    - Running headers (pages 2+) and page footers (`Page N of M | Paperforge-fetch Journal PDF`)
  - Always passes `verify::verify_pdf` (`%PDF-`, `has_text == true`, title & DOI verification).

---

## 5. Input & Output Contracts

### 5.1 Input

`--input` accepts JSONL objects, plain identifiers, or `--input-file` (`.bib`, `.ris`, `.csv`, `.tsv`, `.xlsx`, `.txt`, `.md`):

```json
{"doi":"10.1000/example","title":"Optional title for verification","year":2024}
{"pmid":"12345678"}
{"pmcid":"PMC1234567"}
```

Supported identifiers: DOI (bare, `doi:`, Chinese full-width `doi：`, or `https://doi.org/...`), `PMID:`, `PMCID:`/`PMC...`, `arXiv:`, and `title:<text>`.

### 5.2 Output (`PaperResult` JSONL)

```json
{
  "schema": 1,
  "doi": "10.1148/ryai.20250123",
  "status": "FETCHED_OA",
  "artifact": {
    "path": ".../10.1148_ryai.20250123.xml",
    "sha256": "...",
    "bytes": 84312,
    "format": "jats_xml",
    "source": "ncbi_pmc",
    "verification": {"ok": true, "pages": 0, "has_text": true, "reason": "JATS XML body present"}
  },
  "format_info": {
    "original_format": "jats_xml",
    "pdf_origin": "synthesized_from_jats_xml",
    "synthesized_pdf_path": ".../10.1148_ryai.20250123.pdf",
    "canonical_json_path": ".../10.1148_ryai.20250123.canonical.json",
    "fulltext_md_path": ".../10.1148_ryai.20250123.md",
    "paperforge_ready": true,
    "si_paths": []
  },
  "zotero_key": null,
  "elapsed_ms": 412
}
```

### 5.3 `paperforge-manifest.v2.json` Schema (`paperforge.import_bundle.v2`)

Each entry in `items[]` carries:
- `original_format` (`"pdf"` | `"jats_xml"` | `"html"`), `original_path`, `original_sha256`
- `pdf_path`, `pdf_sha256`, `pdf_origin` (`"native_publisher_pdf"` | `"synthesized_from_jats_xml"` | `"synthesized_from_html"`), `pdf_engine` (`"native_existing"` | `"browser_print_to_pdf"` | `"lopdf_pure_rust"`)
- `synthesized_pdf_path`, `canonical_json_path`, `fulltext_md_path`, `blocks_raw_jsonl_path`
- `supplementary_files[]`, `zotero_key`, `zotero_attach_path` (always a verified PDF)
- `paperforge_ready: bool`, `ocr_bypass_recommended: bool`, `verification`

### 5.4 How PaperForge Should Consume Multi-Format Artifacts

1. **Zotero Attachment**: By default (`--zotero-attach`), `zotero::attach_artifact` uploads the verified original artifact with inferred MIME `contentType` (`application/pdf`, `text/html`, `application/xml`, `text/markdown`) so Zotero stores native snapshots cleanly. When `--ensure-pdf` is set (or PaperForge requires a PDF-only import bundle), upload `zotero_attach_path` / `format_info.synthesized_pdf_path`.
2. **Fast Path (Skip Cloud/GPU PDF OCR for XML/HTML)**: When `ocr_bypass_recommended == true`, feed `blocks.raw.jsonl` directly to `PaperForge-ocr`'s `PreParsedProvider` (or ingest `fulltext.md` + `canonical.json` directly into PaperForge's memory/vector index) while retaining `pdf_path` for visual PDF viewing and page-citation links.
3. **Standard Path (Native Scanned or Publisher PDF)**: Let PaperForge's normal `PaperForge-ocr` pipeline process `pdf_path`.
4. **Error & Exit Semantics**: Only consume artifacts where `artifact.verification.ok == true`; treat per-paper non-success (`NOT_ENTITLED`, `NEEDS_LOGIN`, `MANUAL_REQUIRED`, `NO_OA_VERSION`, etc.) as valid results with exit code `0`.

---

## 6. Environment Variables

- Credentials: `OPENALEX_API_KEY`, `UNPAYWALL_EMAIL`/`PAPERFORGE_FETCH_EMAIL`, `ELSEVIER_API_KEY`, `ELSEVIER_INSTTOKEN`, `WILEY_TDM_TOKEN`, `SPRINGER_API_KEY`.
- Paths: `PAPERFORGE_FETCH_OUTPUT_DIR`, `PAPERFORGE_FETCH_DATA_DIR`, `PAPERFORGE_FETCH_FILENAME_TEMPLATE`.
- Multi-format / PaperForge: `PAPERFORGE_FETCH_ENSURE_PDF` (`1`/`true` to auto-synthesize PDFs for JATS XML & HTML).
- Limits: `PAPERFORGE_FETCH_MAX_COST_USD` (default `1.00`), `PAPERFORGE_FETCH_ROUTE_TIMEOUT_SECS`, `PAPERFORGE_FETCH_DEADLINE_SECS`, `PAPERFORGE_FETCH_GLOBAL_CONCURRENCY`, `PAPERFORGE_FETCH_HOST_CONCURRENCY`, `PAPERFORGE_FETCH_HOST_INTERVAL_MS`.
- Browser & Auth: `PAPERFORGE_FETCH_BROWSER_ENABLED`, `PAPERFORGE_FETCH_BROWSER_HEADLESS`, `PAPERFORGE_FETCH_BROWSER_EXECUTABLE`, `PAPERFORGE_FETCH_BROWSER_TIMEOUT_SECS`, `PAPERFORGE_FETCH_CARSI_IDP`, `PAPERFORGE_FETCH_SHIBBOLETH_WAYF`, `PAPERFORGE_FETCH_NETWORK_PROXY`, `PAPERFORGE_FETCH_ACCEPT_INVALID_CERTS`.
- Zotero: `PAPERFORGE_FETCH_ZOTERO_URL` (default `http://localhost:23119/api`).

Secrets are read from the environment or OS-protected vault paths; never write them into ledger, logs, or repository files.
