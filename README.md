# PaperForge-fetch

Standalone, entitlement-aware, fail-fast Rust full-text acquisition engine for **PaperForge** (built in a single native binary with zero Python/Node runtime required). Official external integration layer: [PaperForge-sdk](https://github.com/LLLin000/PaperForge-sdk) (Rust, protocol `0.1.0`); see [docs/SDK.md](docs/SDK.md) for the CLI/JSON contract and mandatory change rules. Combines 7-source federated search, universal `.xlsx`/`.bib`/`.ris`/CJK DOI ingestion, parallel OA/TDM/institutional routing, strict artifact verification, lossless JATS XML/HTML → searchable journal-typeset PDF synthesis, Zotero 10+ writeback, an embedded HTTP/SSE Floating HUD, and a native stdio MCP server — while strictly respecting copyright, institutional access boundaries, and honest telemetry.

## Status (MegaSwarm v2 · 2026-12-18)

- **Repository**: `D:/L/AI/Paperforge-fetch` (`paperforge-fetch v0.1.0`, Rust 2021)
- **Build & Automated Tests (post-final edit)**:
  - `cargo test`: **182 passed, 0 failed, 0 ignored** (0 warnings)
  - `cargo test --features browser`: **182 passed, 0 failed, 3 ignored** (0 warnings; real-Chrome network smoke tests marked `#[ignore]`)
  - Real-Chrome local lifecycle check (`smoke_real_chrome_one_shot_lifecycle --ignored`): **1 passed, 0 failed** (verified 0 orphan Chrome/Edge PIDs after shutdown)
  - `cargo build --release --features browser`: **succeeded** (`target/release/paperforge-fetch.exe`, `28,153,856` bytes, 0 warnings)
- **Core Capabilities**:
  - **Turnkey Onboarding & Multi-School Gateways (`init`, `schools`, `config`, `doctor`)**: school preset search, Sangfor WRD/Wengine (with `vpn.zju.edu.cn` aTrust isolation & Springer 406 per-publisher direct fallback), EZproxy (`login?url=` & `{host_dashed}`), CARSI/Shibboleth/OpenAthens WAYFless URLs, SOCKS5 campus connector, explicit Netscape `cookies.txt` import, and zero-password `SessionVault` (`<data_dir>/session-vault.json`).
  - **Federated Discovery & Universal Input Parsing**: parallel search across OpenAlex, Crossref, PubMed, EuropePMC, Semantic Scholar, arXiv, and bioRxiv/medRxiv (`search --oa`, forward/backward citation expansion); native parser for `.xlsx` (pure Rust `flate2`), `.bib`, `.ris`, `.csv`/`.tsv`, CSL-JSON, JSONL, APA lists, and Chinese full-width/punctuation DOIs (`１０．`/`doi：`).
  - **50-DOI Bulk Prefetch + Checkpointed Batch FSM (`JobManager`)**: single-request OpenAlex 50-DOI metadata prefetch, adaptive per-host rate limiting, HTTP/2 multiplexing, atomic checkpointed pause/resume/cancel/retry-failed (`jobs`), tidy filename templates, and BibTeX/RIS/CSL-JSON/EndNote `.enw` + `download_results.json`/`.csv` exports.
  - **Publisher-Grouped One-Shot Unlock & Browser Lifecycle**: N queued DOIs hitting the same publisher SSO/challenge collapse into **1** HUD unlock card (`PublisherUnlockGroup`); 1 user login cascades all N papers in parallel with **0 extra browser launches**. CDP event-driven waits (0 polling), idle auto-close, and OS process-tree cleanup (`taskkill /F /T /PID` / Unix descendant kill). Confirmed `NOT_ENTITLED` and paywall/nav boilerplate HTML never spawn browsers or pollute output.
  - **PaperForge Multi-Format & Journal-Typeset PDF Synthesis (`--ensure-pdf`, `render-pdf`, `export-paperforge`)**: adapts JATS XML & publisher HTML into `canonical.json`, GFM `fulltext.md`, `PaperForge-ocr` bypass `blocks.raw.jsonl`, Obsidian Clipper YAML-MD, and verified searchable two-column journal-style PDFs (`lopdf` pure-Rust Tier B in ~28 ms + optional Chrome `Page.printToPDF` Tier A). Pushes Zotero 10+ attachments with original MIME types and uppercase `"DOI"`.
  - **Zero-Polling Floating HUD & Native Stdio MCP Server**: loopback HTTP/SSE (`127.0.0.1:18738`) with `Live` drag-and-drop batch view, `Search`, `Vault`, and `Telemetry` tabs; plus `paperforge-fetch mcp` exposing 13 structured JSON-RPC 2.0 tools over stdio.
- **Honest Verification & Benchmark Summary (`benchmarks/honest-benchmark-results.json`, release binary, `sample_count=50`)**:
  - **Deterministic Local Mock (50-DOI harness)**: persistent TCP ping **0.079 ms** p50; in-memory `WarmCache` single **0.30 ms** p50 (batch-50 **17,655.4 papers/s**); `LocalReuse` **1.49 ms** p50; `WarmDaemon` sequential cold mock network **22.28 ms** p50 (**7.8× faster** than v1 174.42 ms); `ColdBatch-50` parallel uncached with bulk prefetch **487.93 ms** (**102.5 papers/s**); `ColdNetwork` CLI start **70.09 ms** p50.
  - **Live ZJU Campus Network (2026-12-18, no TDM keys, no WebVPN ticket, `browser_enabled=false`)**: **8/16** publisher DOIs auto-fetched & strictly verified (`0` browsers); **7/16** challenge/403 DOIs returned `BLOCKED_BY_HOST` (`manual_solvable: true`, 1.4–3.3 s, 0 uninvited browsers); **1/16** (Bone & Joint 2009 paywall+abstract page) strictly rejected as `VERIFY_REJECTED`; plus live 7/7 federated search (**3.15 s**) and live JATS→PDF Tier B (**27.9 ms**, 17 pages, `verified_ok: true`) & Tier A (**471.6 KB**, 16 pages, visually verified clean margins/footers).
  - **Not yet verified live**: paid TDM API keys (Elsevier/Wiley/Springer/OpenAlex), non-ZJU live EZproxy/CARSI gateways, live Zotero 10+ desktop attachment (`localhost:23119` offline during test run), and the 2 remaining `#[ignore]` external Chrome tests.

## Quickstart

```powershell
# Build release binary with real-Chromium browser & Floating HUD support
cargo build --release --features browser

# 0. Interactive first-run setup, school presets, and diagnostics
.\target\release\paperforge-fetch.exe init
.\target\release\paperforge-fetch.exe schools ezproxy
.\target\release\paperforge-fetch.exe doctor

# 1. Start the long-lived daemon + Floating HUD (127.0.0.1:18737 / :18738)
.\target\release\paperforge-fetch.exe daemon --listen 127.0.0.1:18737 --ui-port 18738 --hud

# 2. Federated OA search & direct batch acquisition from .xlsx / .bib / .ris / DOIs
.\target\release\paperforge-fetch.exe search "rotator cuff tendon" --oa --limit 10
.\target\release\paperforge-fetch.exe batch --use-daemon --institution --ensure-pdf --input-file papers.xlsx --report-dir ./out/reports

# 3. Synthesize a standalone journal-typeset PDF & export a PaperForge import bundle
.\target\release\paperforge-fetch.exe render-pdf article.xml --out article_journal.pdf
.\target\release\paperforge-fetch.exe export-paperforge --input results.jsonl --output-dir ./paperforge-bundle

# 4. Run native stdio MCP server (for Claude Code / Cursor / Antigravity / Codex)
.\target\release\paperforge-fetch.exe mcp

# 5. Inspect session vault (zero secrets) or shut down daemon & managed browsers cleanly
.\target\release\paperforge-fetch.exe sessions --daemon-addr 127.0.0.1:18737
.\target\release\paperforge-fetch.exe shutdown --daemon-addr 127.0.0.1:18737
```

## Reproducible Benchmarks & Tests

```powershell
# Default & full-feature test suites
cargo test
cargo test --features browser

# Local real-Chrome orphan-PID lifecycle check
cargo test --features browser --test manual_unlock_and_lifecycle smoke_real_chrome_one_shot_lifecycle -- --ignored --nocapture

# Honest 50-DOI mock benchmark (Cold CLI, Warm Daemon, Cold Batch-50, Local Reuse, Warm Cache)
python benchmarks/run_benchmarks.py --exe target/release/paperforge-fetch.exe --mock-count 50

# Include live campus-network matrix, federated search, and JATS->PDF synthesis
python benchmarks/run_benchmarks.py --exe target/release/paperforge-fetch.exe --mock-count 50 --live
```

## Documents

- [docs/PUBLISHER-ACCESS-REPORT.md](docs/PUBLISHER-ACCESS-REPORT.md) — publisher policies, 16-task live matrix, v1→v2 honest mock-50 & live benchmarks, journal PDF preview checks, and test counts
- [docs/INSTITUTIONAL-ACCESS.md](docs/INSTITUTIONAL-ACCESS.md) — multi-school WRD/CARSI/EZproxy/custom gateways, Session Vault, grouped 1-shot unlock, browser lifecycle, and Floating HUD / Daemon APIs
- [docs/SDK.md](docs/SDK.md) — SDK 0.1.0 external contract (PaperForge-sdk): commands, JSON/JSONL fields, status mapping, artifacts, and mandatory change rules
- [docs/PAPERFORGE-INTEGRATION.md](docs/PAPERFORGE-INTEGRATION.md) — PaperForge v2 ingestion contract (`canonical.json`, `fulltext.md`, `blocks.raw.jsonl`, `--ensure-pdf`, Zotero 10+ writeback)
- [docs/SCANSCI-COMPARISON.md](docs/SCANSCI-COMPARISON.md) — honest feature & compliance comparison vs. `Rimagination/scansci-pdf`
- [docs/PRODUCTIZATION-AUDIT.md](docs/PRODUCTIZATION-AUDIT.md) — MegaSwarm v2 gap closure matrix and MCP client configuration snippets
- [docs/STRATEGY.md](docs/STRATEGY.md) & [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — source ladder, entitlement-first design, and Rust internals
- [benchmarks/run_benchmarks.py](benchmarks/run_benchmarks.py) & [benchmarks/honest-benchmark-results.json](benchmarks/honest-benchmark-results.json) — reproducible benchmark harness and latest measured JSON output

## Hard Boundaries

- No paywall, CAPTCHA, Cloudflare/Akamai/DataDome, or licensing bypass.
- No CAPTCHA solving, proxy rotation, fingerprint spoofing, password storage, external Chrome cookie-DB scraping, or shared institutional credentials.
- No relaxed verification: PDFs, JATS XML, and HTML fulltext must pass strict format, body, and identifier/title checks before atomic write.
- No fake performance claims: `warm_cache` and `local_reuse` are never conflated with `cold_network` / `warm_daemon`.
- Zotero remains the authoritative bibliographic store; no direct edits to Zotero SQLite.
