# Competitive Comparison: PaperForge-fetch vs. `Rimagination/scansci-pdf`

> **Benchmark Date**: 2026-12-17  
> **Reference Snapshot**: `Rimagination/scansci-pdf` v1.21.0 (`README.md`, `docs/REFERENCE.md`, `pyproject.toml`, `skills/scansci-pdf/SKILL.md`, `.mcp.json`) vs. `PaperForge-fetch` (`v0.1.0` MegaSwarm v2).  
> **Compliance Principle**: This comparison is strictly honest. Where `scansci-pdf` uses grey/piracy mirrors or anti-bot evasion, `PaperForge-fetch` **intentionally** draws a hard legal boundary and does not compete on bypasses.

---

## 1. Executive Summary

| Dimension | `PaperForge-fetch` (Rust) | `Rimagination/scansci-pdf` (Python 3.11) |
|---|---|---|
| **Runtime & Packaging** | Single native Rust binary (`paperforge-fetch`), zero Python/Node runtime required; optional `--features browser` (`chromiumoxide`) | Python ≥ 3.11 + `pymupdf` + `openpyxl` + `uvicorn` + `mcp[cli]` + optional `pycryptodome` (`[vpnsci]`), `patchright`, `camoufox[geoip]`, Cython `.pyx` |
| **Access Philosophy** | **100% Legal-Only**: OA APIs, official TDM APIs, campus IP / WebVPN / CARSI / EZproxy, single-shot user-driven browser auth | Hybrid (`fastest` default): OA + TDM + institutional + **Sci-Hub / LibGen / Tor / FlareSolverr / `proxy_pool` / `camoufox`** (`legal_only` opt-in) |
| **Execution Architecture** | Long-lived event-driven TCP JSONL daemon + embedded loopback HTTP/SSE Floating HUD + native MCP server (`stdio` and loopback `streamable_http` via `--http`) | CLI + MCP server (`stdio` / `streamable_http` via `uvicorn`), file-based `.doi_index.json` cache |
| **Batch & State Engine** | Deterministic per-paper FSM + atomic checkpointed `JobManager` (pause/resume/cancel/retry-failed) + bulk 50-DOI metadata prefetch + publisher-grouped 1-shot unlock queue | Lane-based batch (`batch --lanes`), `.doi_index.json` TTL cache, auto-stop whole batch after 3 consecutive IP blocks |
| **Verification Rigor** | Strict `%PDF-` / page count / text layer / DOI & title match / publisher template PDF filter (`Author-Document.pdf`) / teaser HTML rejection | PDF magic/size validation + `(source × publisher)` negative cache + `.caj` extension preservation |
| **Institutional UX** | **100+ embedded bilingual school presets** (`schools` CLI/MCP + `<data_dir>/schools.json` overrides); **publisher-grouped 1-shot unlock**: 1 browser window unlocks N queued same-publisher papers in parallel; `SessionVault` (zero passwords); aTrust vs WRD isolation; per-publisher WebVPN 406 fallback | `schools` preset search (100+ CN universities), WRD WebVPN, CARSI, EZproxy (`login?url=` & `{host_dashed}`), SOCKS5 connector, Netscape `cookies.txt` import, auto-relogin |
| **PaperForge / Multi-Format** | Native JATS XML + HTML + PDF -> `canonical.json`, `fulltext.md`, searchable synthesized PDF (`ensure_pdf`), `manifest.v2.json` | PDF default + optional `--md` (`pymupdf4llm`) + `--si` supplementary materials; JATS XML saved raw for Springer TDM |
| **GUI / Live Visibility** | Native frameless **Floating HUD** (loopback HTTP + SSE `/events`) with drag-and-drop batch input, federated search, live FSM progress, grouped unlock cards, Session Vault, and cold-vs-warm telemetry | CLI / Agent chat output + `download_results.json` (`error_type`, `source_failures`, `agent_hint`) |

---

## 2. Feature-by-Feature Matrix

### 2.1 Core Runtime, Performance & Concurrency

| Capability | `PaperForge-fetch` | `scansci-pdf` | Assessment |
|---|---|---|---|
| **Language & Cold Startup** | Rust 2021 native binary; measured Cold CLI Start (mock HTTP + full PDF verify + atomic write) **53.86 ms p50**; persistent daemon ping **0.051 ms p50** | Python 3.11 interpreter + `pymupdf`/`openpyxl` imports (~hundreds of ms to seconds cold start); optional Cython `.pyx` core | **PaperForge-fetch crushes** on startup, memory footprint, and zero-dependency distribution |
| **Bulk Metadata Resolution** | Batch OpenAlex `filter=doi:a\|b\|...` (50 DOIs in 1 request) + Crossref batching before racing | Per-item / queue preparation (`prepare_queue`) | **PaperForge-fetch wins** on cold batch-50 metadata latency |
| **Concurrency & Rate Limiting** | Global semaphore acquired *after* host spacing (zero global-slot starvation), adaptive per-host pacing, HTTP/2 multiplexing + pool pre-warming, speculative race with `CancellationToken` on first verified win | `hedge` / `full` single-paper race, static `request_delay_min`–`max` (2–5 s default), `batch_workers` (10 default) | **PaperForge-fetch wins**: avoids self-inflicted 2–5 s artificial delays while still protecting publisher hosts |
| **Persistence & Hot Cache** | SQLite WAL (`PRAGMA synchronous=NORMAL`, `temp_store=MEMORY`) + batched async writer + in-memory `RwLock` hot index + explicit `CacheTier` telemetry (`warm_cache`, `local_reuse`, `warm_daemon`, `cold_network`) | `.doi_index.json` file with `cache_ttl_hours` (168 h default) | **PaperForge-fetch wins**: concurrent-safe SQLite WAL + honest separation of hot cache vs. cold network |

### 2.2 Discovery, Input Parsing & Citation Export

| Capability | `PaperForge-fetch` | `scansci-pdf` | Assessment |
|---|---|---|---|
| **Federated Search** | OpenAlex, Crossref, PubMed, EuropePMC, Semantic Scholar, arXiv, bioRxiv/medRxiv; author search, year/OA filters, `cited_by_count` / `year` / `relevance` sort, availability badges | OpenAlex, Crossref, Semantic Scholar, NCPSSD (+ optional external `scansci-find` 13-source CLI & commercial `Sciverse` API) | **Parity on core open sources**; `scansci-pdf` adds optional paid `Sciverse` semantic chunks & `scansci-find` |
| **Citation Graph Expansion** | Forward/backward citations via OpenAlex (`referenced_works` / `cited_by`) + OpenCitations COCI | `scansci_pdf_expand_citations` (Semantic Scholar / OpenCitations) | **Parity** |
| **Universal Input Parsing** | DOI, URL, PMID, PMCID, arXiv ID, Chinese DOI normalization (`10.3969`, full-width digits, `doi：` prefix, trailing CJK punctuation), BibTeX (`.bib`), RIS (`.ris`), CSV/TSV, Excel (`.xlsx`), APA/free-text lines, JSONL | DOI, arXiv, URL, `.xlsx`, `.csv`, `.tsv`, `.bib`, APA, `.txt` | **Parity** (with native Rust zero-Python `.xlsx` reader) |
| **Channel Pre-Classification** | Pre-download classification (`OA_DIRECT`, `NEEDS_INSTITUTION`, `LIKELY_NOT_ENTITLED`, `UNKNOWN`) before spending browser/publisher quota | `prepare_queue` channel prediction | **Parity** |
| **Naming & Citation Export** | Configurable templates (`{first_author}_{year}_{short_title}`, `{doi_safe}`, etc.); export to **BibTeX, RIS, CSL-JSON, EndNote (`.enw`)** | `Author_Year_Title.pdf`; export BibTeX, RIS, EndNote | **PaperForge-fetch equals & adds CSL-JSON** |

### 2.3 Publishers, OA Sources & Verification

| Capability | `PaperForge-fetch` | `scansci-pdf` | Assessment |
|---|---|---|---|
| **OA Providers** | OpenAlex, Unpaywall, EuropePMC, NCBI PMC (`eutils` JATS XML), arXiv, bioRxiv/medRxiv, DOAJ, CORE, OpenAIRE, NCPSSD | OpenAlex, Unpaywall, DOAJ, EuropePMC, CORE, PMC, arXiv, OpenAIRE, NCPSSD | **Parity** |
| **Publisher Policies** | 25+ publisher strategies: medical/clinical core (Springer/BMC/Nature, Wiley, Elsevier/ScienceDirect, SAGE, LWW, JBJS/Ovid, Bone & Joint, Taylor & Francis, BMJ, RSNA, JOSPT, Oxford Academic, MDPI, PMC) + STM expansion (ACM, ACS, AIP, APS, ASCE, Copernicus, IEEE, IOP, RSC, Royal Society, Science/AAAS) + legal CN campus/official sites (NCPSSD, Magtech/journal direct, campus-IP Wanfang/CQVIP/CNKI with `.caj` preservation) | 18 named STM publishers + Generic + CN (NCPSSD, CN journal direct, CNKI/Wanfang/CQVIP via campus IP or CARSI) | **PaperForge-fetch covers clinical/medical publishers deeper** (LWW, JBJS, Bone & Joint, BMJ, RSNA, JOSPT) while matching STM & legal CN routes |
| **TDM APIs** | Elsevier Article Retrieval (`X-ELS-Status` parser + CPE `EGRESS_NOT_INSTITUTIONAL` distinction), Wiley TDM, Springer Nature TDM (`entitled` / `not_entitled` / `invalid_key` probe) | Elsevier API + Springer TDM | **PaperForge-fetch wins** on explicit entitlement vs. egress-IP vs. invalid-key classification |
| **Artifact Verification** | Strict `%PDF-`, page count, non-empty text layer, DOI/title match, publisher template PDF rejection (`Author-Document.pdf`), short paywall teaser HTML rejection | Basic PDF validation + `(source × publisher)` negative cache | **PaperForge-fetch crushes**: zero silent corrupt/wrong-paper files |
| **Supplementary Materials (SI)** | Optional SI link extraction & download within the same entitled session, indexed in PaperForge export bundle | `--si` flag for supplementary files | **Parity** |

### 2.4 Institutional Access, Browser Lifecycle & Error Recovery

| Capability | `PaperForge-fetch` | `scansci-pdf` | Assessment |
|---|---|---|---|
| **WebVPN / Proxy Gateways** | **100+ embedded bilingual school presets** (WRD/Wengine, CARSI, Shibboleth, EZproxy `login?url=` & `{host_dashed}`, plus user-extensible `<data_dir>/schools.json`), aTrust `vpn.zju.edu.cn` guard, Custom templates, SOCKS5 campus connector (`network_proxy`), explicit opt-in self-signed TLS | WRD WebVPN (100+ CN school presets), CARSI, EZproxy (`login?url=` & `{host_dashed}`), EasyConnect/aTrust SOCKS5 + self-signed TLS opt-in | **Parity on legal gateways** (with user-extensible JSON catalog & bilingual search) |
| **Browser Management** | Single persistent headless Chromium (`--features browser`) with event-driven CDP lifecycle, plus isolated standalone Chrome for interactive manual unlock (inspects local `/json/list` during human sign-in without attaching CDP/spoofing flags, with Chrome sandboxing enabled by default), idle auto-close, and OS process-tree cleanup (`taskkill /F /T /PID` / Unix descendant kill) = 0 orphan processes | `patchright` / `camoufox` / `ego-lite` CDP | **PaperForge-fetch wins** on deterministic browser lifecycle, sandboxing defaults, and zero-orphan guarantees |
| **Batch Unlock UX** | **Publisher-Grouped One-Shot Unlock**: 12 queued Elsevier papers collapse into **1** HUD unlock card; 1 user login cascades all 12 in parallel with **0** extra browser launches | Per-channel `login` + `auto_relogin` pre-check | **PaperForge-fetch wins** for multi-paper paywall batches |
| **Session Persistence** | `SessionVault` (`<data_dir>/session-vault.json`): atomic `0600` writes, secret-redacted debug/APIs, password-key stripping, hot-reload via file stamp / `ReloadAuth`, explicit user Netscape `cookies.txt` import | Cookie jar + Netscape `cookies.txt` import + **auto-reading local Chrome cookie DB (CARSI)** | **PaperForge-fetch wins on security boundary** (never scrapes user's external Chrome SQLite cookie DB) |
| **Egress IP & Entitlement Clarity** | Distinguishes `NOT_ENTITLED` (0 browsers) vs. `EGRESS_NOT_INSTITUTIONAL` (e.g., proxy shifted IP off campus / Elsevier CPE) vs. `MANUAL_REQUIRED` vs. `NETWORK_ERROR` (SAGE TLS EOF) | `error_type`, `action`, `source_failures`, `agent_hint`, CPE warning in docs | **PaperForge-fetch wins** via typed `OutcomeStatus` + `OutcomeCategory` + `PendingManualAction` |
| **Batch IP-Block Protection** | Per-host circuit breaker: pauses/parks *only* the blocked publisher host lane after consecutive `ip_blocked` / `429` responses while unaffected publishers finish normally | Cancels the **entire** batch after 3 consecutive IP blocks | **PaperForge-fetch wins**: granular per-host isolation instead of aborting unrelated publishers |

### 2.5 AI Agent (MCP) & PaperForge Downstream Integration

| Capability | `PaperForge-fetch` | `scansci-pdf` | Assessment |
|---|---|---|---|
| **MCP Transport** | Native zero-dependency Rust JSON-RPC 2.0 supporting both `stdio` (`paperforge-fetch mcp`) and loopback `streamable_http` (`paperforge-fetch mcp --http [127.0.0.1:18739]`) | Python `mcp[cli]` (`stdio` + `streamable_http` via `uvicorn` + Docker) | **PaperForge-fetch matches both transports** with zero Python/Node dependencies and fast native startup |
| **MCP Tool Surface** | Focused high-signal toolset (`search_papers`, `parse_references`, `expand_citations`, `prepare_queue`, `fetch_papers`, `get_job_status`, `control_job`, `session_status`, `trigger_manual_unlock`, `export_citations`, `export_paperforge`, `zotero_push`, `doctor`) | 20 tools (`download`, `batch_download`, `cache_clear`, `search`, `find`, `expand_citations`, `prepare_queue`, `parse_list`, `sciverse`, `sciverse_setup`, `login`, `channel_status`, `schools`, `elsevier_setup`, `springer_setup`, `citation`, `zotero_push`, `config`, `diagnostics`, `tor`) | **PaperForge-fetch wins on agent workflow control**: native `get_job_status` / `control_job` (pause/resume/cancel/retry-failed) + `export_paperforge` |
| **Multi-Format Adaptation** | **JATS XML & HTML -> `canonical.json` + `fulltext.md` + searchable synthesized PDF** (`lopdf` pure-Rust fallback + headless Chrome `Page.printToPDF` when enabled) + `manifest.v2.json` | PDF -> Markdown (`--md` via `pymupdf4llm`); Springer JATS XML kept raw with no PDF synthesis | **PaperForge-fetch crushes**: PaperForge always receives a verified, searchable PDF + structured JSON/Markdown even from XML/HTML-only sources |
| **Floating HUD** | Embedded loopback HTTP/SSE desktop command center (`Live`, `Search`, `Vault`, `Telemetry`, drag-and-drop batch files, grouped unlock cards) | None (CLI + chat only) | **PaperForge-fetch unique advantage** |
| **Zotero Integration** | Zotero 10+ Local API writeback (`http://localhost:23119/api`, never touches Zotero SQLite) | `scansci_pdf_zotero_push` | **Parity** |

---

## 3. Intentional Legal Compliance Boundaries (Non-Goals)

`PaperForge-fetch` explicitly refuses to implement the following `scansci-pdf` capabilities, even as optional flags:

1. **No Grey/Piracy Mirrors**: No Sci-Hub, no LibGen, no mirror lists, no embedded Tor client (`scansci_pdf_tor`) for bypassing copyright blocks.
2. **No Anti-Bot / WAF Evasion**: No FlareSolverr integration, no `camoufox` fingerprint spoofing, no `proxy_pool` IP rotation to evade publisher rate limits.
3. **No Silent External Cookie Scraping**: Never reads the user's daily browser SQLite cookie database automatically; users either sign in visibly inside the managed session or explicitly import a `cookies.txt` file they exported.
4. **No Password Storage**: Institutional credentials and passwords never enter CLI flags, config files, logs, MCP responses, or `SessionVault`.
5. **No Unverified File Writes**: Never renames a `.caj`, HTML teaser, or publisher copyright template (`Author-Document.pdf`) to `.pdf` or inserts unverified files into the output directory.

---

## 4. Summary Verdict

- **Choose `PaperForge-fetch`** when you need a fast, zero-dependency, legally defensible engine with strict verification, resumable batch FSM jobs, one-shot publisher-grouped institutional unlocks, a live floating HUD, and guaranteed searchable PDFs + canonical JSON/Markdown for downstream ingestion (PaperForge / Zotero / RAG).
- **Where `scansci-pdf` differs**: It bundles grey-source/anti-bot fallbacks (`Sci-Hub`/`LibGen`/`Tor`/`FlareSolverr`), optional paid `Sciverse` semantic evidence search, Docker packaging, and pre-packaged multi-IDE plugin marketplace bundles (`DSH`/`Qoder`/`ZCode`).
