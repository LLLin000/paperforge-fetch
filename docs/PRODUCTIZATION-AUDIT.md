# Productization Gap Audit & Closure (`PaperForge-fetch` MegaSwarm v2)

> **Audit Date**: 2026-12-17  
> **Scope**: End-to-end usability, onboarding, batch resilience, multi-format PaperForge compatibility, AI-agent MCP integration, floating HUD command center, and competitive parity against `Rimagination/scansci-pdf` under strict legal-only compliance.

---

## 1. Executive Summary

Prior to MegaSwarm v2, `PaperForge-fetch` already solved the hardest legal acquisition problems (5-lane entitlement router, strict verification, one-shot browser unlock, persistent `SessionVault`, and an SSE HUD), but still behaved like an engineering engine rather than a turnkey product for researchers, AI agents, and PaperForge pipelines.

This audit systematically inspected every workflow touchpoint—from first-run setup to multi-format PaperForge ingestion—and closed **10 core productization gaps** across 8 modules without relaxing verification or crossing legal boundaries.

---

## 2. Gap Matrix & Closures

| # | Gap Identified | User / Agent Impact Before v2 | Closure Implemented in MegaSwarm v2 | Owning Module(s) |
|---|---|---|---|---|
| **G1** | **No turnkey onboarding (`init`) & config ergonomics** | Users had to manually assemble 8–12 environment variables before their first institutional fetch | Added `init` onboarding wizard, `config get/set`, `schools` preset search (ZJU/THU/PKU/SJTU/generic EZproxy), `CARSI`/`Shibboleth`/`OpenAthens` WAYFless URLs, `{host_dashed}` EZproxy template, SOCKS5 campus connector (`network_proxy`), explicit Netscape `cookies.txt` import, and `doctor` diagnostics (zero passwords stored) | `src/main.rs`, `src/institution.rs`, `src/config.rs`, `src/session_vault.rs` |
| **G2** | **Rigid identifier-only input** | CLI/daemon required DOIs/PMIDs/PMCIDs/arXiv IDs or `title:` prefix; failed on `.bib`, `.ris`, `.xlsx`, CSV, APA lists, or Chinese full-width DOIs | Universal `input_parser`: auto-detects & parses DOIs (incl. CJK full-width `１０．` / `doi：` / trailing `。`), URLs, PMIDs, PMCIDs, arXiv IDs, APA/Vancouver text, BibTeX, RIS, CSL-JSON, JSONL, CSV/TSV, Markdown, and `.xlsx` (pure-Rust ZIP/deflate via `flate2`) + title-to-DOI resolution | `src/input_parser.rs`, `src/search.rs` |
| **G3** | **No built-in paper discovery or citation graph** | Users had to search externally before passing DOIs to `PaperForge-fetch` | Added federated search (`OpenAlex`, `Crossref`, `PubMed`, `Europe PMC`, `arXiv`, `bioRxiv`/`medRxiv`, `Semantic Scholar`) with year/OA/author/journal filters, citation sort, deduplication, availability badges (`OaPdf`/`PmcXml`/`Preprint`/`InstitutionalLikely`), forward/backward citation expansion, and pre-download channel prediction | `src/search.rs` |
| **G4** | **Cold batch latency & no checkpointed pause/resume** | Large batches ran per-DOI OpenAlex/Unpaywall lookups, lacked pause/resume/retry-failed, and couldn't survive daemon restarts | Added 50-DOI bulk OpenAlex metadata prefetch (`resolve_batch_metadata`), `.buffer_unordered` + adaptive per-host pacing + HTTP/2 pool pre-warm + SQLite WAL batched writer + deterministic `JobManager` FSM with atomic checkpoints (`<data_dir>/jobs/*.json`), `Pause`/`Resume`/`Cancel`/`RetryFailed`, live throughput & ETA | `src/state_machine.rs`, `src/router.rs`, `src/ratelimit.rs`, `src/ledger.rs`, `src/http.rs` |
| **G5** | **Multi-paper paywall popup fatigue** | N papers hitting the same publisher SSO/challenge each looked like separate manual actions | Added `PublisherUnlockCoordinator` / `PublisherUnlockGroup`: collapses N queued same-scope DOIs into **1** unlock card (`waiting_dois`); once the user signs in once, all N DOIs cascade in parallel with **0** extra browser opens | `src/state_machine.rs`, `src/router.rs`, `src/events.rs`, `src/ui_server.rs` |
| **G6** | **Mixed-format friction for PaperForge & Zotero** | PMC/Springer TDM/Bone & Joint often yield JATS XML or HTML fulltext, while Zotero & PaperForge PDF pipelines expect `application/pdf` | Added `format_adapter`: lossless JATS XML & HTML → `canonical.json` + GFM `fulltext.md` + `blocks.raw.jsonl` + **searchable synthesized PDF** (`lopdf` pure-Rust fallback + optional headless Chrome `Page.printToPDF`), optional PDF→Markdown (`--md`), SI attachment tracking, and `paperforge-manifest.v2.json` bundle export | `src/format_adapter.rs`, `src/browser.rs`, `src/browser_manager.rs` |
| **G7** | **Cryptic / machine-only filename & citation output** | Output files defaulted to raw DOI stems (`10.1038_nature12373.pdf`) with no citation export | Added customizable Windows-safe filename templates (`{first_author}_{year}_{short_title}_{doi}`) and multi-format citation export (**BibTeX, RIS, CSL-JSON, EndNote `.enw`**) | `src/export.rs`, `src/config.rs` |
| **G8** | **Unactionable failure telemetry in batch runs** | Callers saw raw status strings without structured per-source diagnosis or next steps | Added `BatchSummaryReport` (`download_results.json` & `.csv`) with `error_type`, `next_step`, `agent_hint`, `source_failures[]`, `CacheTier` breakdown, and Elsevier CPE `EGRESS_NOT_INSTITUTIONAL` vs. `NOT_ENTITLED` distinction | `src/export.rs`, `src/domain.rs`, `src/providers/publishers.rs` |
| **G9** | **No native MCP server for AI agents** | AI agents (Claude Code, Cursor, Antigravity, Codex) had to shell out to CLI commands and parse text | Implemented zero-dependency native Rust stdio JSON-RPC 2.0 MCP server (`paperforge-fetch mcp`) exposing 13 structured tools (`search_papers`, `parse_references`, `expand_citations`, `fetch_papers`, `get_job_status`, `control_job`, `session_status`, `trigger_manual_unlock`, `export_citations`, `export_paperforge`, `zotero_push`, `schools`, `doctor`) | `src/mcp.rs`, `src/main.rs` |
| **G10** | **HUD lacked search, drag-drop, and batch controls** | Floating HUD only showed live download status and manual unlock cards | Upgraded Floating HUD (`src/ui_server.rs`, `ui/*`) with federated **Search** tab + availability badges, drag-and-drop `.bib`/`.ris`/`.csv`/`.xlsx`/`.txt` parsing, live FSM batch controls (`Pause`/`Resume`/`Retry Failed`/`Cancel`), throughput & ETA, grouped unlock cards, `JATS→PDF` / `PaperForge Ready` badges, 1-click Citation & PaperForge export, and upgraded CARSI/EZproxy/Zotero Vault tab | `src/ui_server.rs`, `ui/*`, `src/daemon.rs` |

---

## 3. MCP Client Configuration Snippets

`paperforge-fetch mcp` runs as a single native binary over stdio JSON-RPC 2.0 (all logs go strictly to `stderr`; `stdout` carries only JSON-RPC frames).

### 3.1 Claude Code / Claude Desktop / Cursor / Windsurf (`mcpServers`)

```json
{
  "mcpServers": {
    "paperforge-fetch": {
      "command": "D:/L/AI/Paperforge-fetch/target/release/paperforge-fetch.exe",
      "args": ["mcp"],
      "env": {
        "PAPERFORGE_FETCH_OUTPUT_DIR": "D:/L/AI/Paperforge-fetch/out",
        "PAPERFORGE_FETCH_INSTITUTION_ENABLED": "1",
        "PAPERFORGE_FETCH_INSTITUTION_MODE": "auto",
        "UNPAYWALL_EMAIL": "researcher@university.edu"
      }
    }
  }
}
```

### 3.2 Antigravity (`mcp_config.json`)

```json
{
  "mcpServers": {
    "paperforge-fetch": {
      "command": "paperforge-fetch",
      "args": ["mcp"],
      "env": {
        "PAPERFORGE_FETCH_INSTITUTION_ENABLED": "1",
        "PAPERFORGE_FETCH_INSTITUTION_MODE": "auto",
        "PAPERFORGE_FETCH_ENSURE_PDF": "1"
      }
    }
  }
}
```

---

## 4. Remaining Honest Boundaries

1. **Live Paid TDM Keys & Non-ZJU Gateways**: Elsevier/Wiley/Springer paid TDM keys and non-ZJU university CARSI/EZproxy live portals require credentials or campus networks belonging to those institutions and are verified via deterministic mocks unless live keys are supplied.
2. **Real-Chrome Interactive Smoke Tests**: Marked `#[ignore]` in Cargo tests when running headless CI; real-Chrome orphan-PID verification requires a local Chrome/Edge installation.
3. **Legal-Only Guarantee**: All 10 closures preserve the hard boundary against CAPTCHA/WAF bypasses, piracy mirrors (`Sci-Hub`/`LibGen`), password storage, and unverified artifact writes.
