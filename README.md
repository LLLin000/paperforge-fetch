# PaperForge-fetch

Standalone, entitlement-aware, fail-fast Rust full-text acquisition engine for **PaperForge** (built in a single native binary with zero Python/Node runtime required). Official external integration layer: [PaperForge-sdk](https://github.com/LLLin000/PaperForge-sdk) (`v0.3.1`, Rust, protocol `0.1.0`); see [docs/SDK.md](docs/SDK.md) for the CLI/JSON contract and mandatory change rules. Combines **7 default federated search sources + optional Semantic Scholar** (OpenAlex, Crossref, PubMed, Europe PMC, arXiv, bioRxiv/medRxiv, CORE, plus optional Semantic Scholar), universal `.xlsx`/`.bib`/`.ris`/CJK DOI ingestion, 197 bilingual university WebVPN/CARSI/EZproxy presets, parallel OA/TDM/institutional routing, strict artifact verification, lossless JATS XML/HTML → searchable journal-typeset PDF synthesis, universal Zotero 6/7/8/10 Connector writeback, an embedded HTTP/SSE Floating HUD, and a native MCP server (`stdio` and loopback Streamable HTTP) — while strictly respecting copyright, institutional access boundaries, and honest telemetry.

## Current release status (v0.1.7)

- **Repository**: `paperforge-fetch v0.1.7`, Rust 2021; official external boundary is
  [PaperForge-sdk](https://github.com/LLLin000/PaperForge-sdk) (`v0.3.1` / protocol `0.1.0`,
  [docs/SDK.md](docs/SDK.md)).
- **Release binaries (4-target matrix)**:
  - `paperforge-fetch-windows-x64.zip` (`x86_64-pc-windows-msvc`, includes native `paperforge-widget.exe`)
  - `paperforge-fetch-macos-arm64.tar.gz` (`aarch64-apple-darwin`)
  - `paperforge-fetch-macos-x64.tar.gz` (`x86_64-apple-darwin`)
  - `paperforge-fetch-linux-x64.tar.gz` (`x86_64-unknown-linux-gnu`)
- **Core capabilities**:
  - Federated search (`search`) across **7 default sources + optional Semantic Scholar** (OpenAlex, Crossref, PubMed, Europe PMC, arXiv, bioRxiv/medRxiv, CORE, plus opt-in `semanticscholar`) and universal input parsing (`.xlsx`, `.bib`, `.ris`, `.csv`, `.tsv`, `.jsonl`, DOIs including CJK/full-width forms, PMIDs, PMCIDs, arXiv IDs).
  - **197 built-in university gateway presets** (`schools [QUERY] [--json]`) covering WRD WebVPN, CARSI, Shibboleth, and EZproxy with bilingual Chinese/English/abbreviation search, optional `<data_dir>/schools.json` overrides, and one-shot `webvpn-login` / `publisher-login` interactive browser auth helpers.
  - True incremental line-by-line `--jsonl` streaming on `fetch` and `batch`, structured stderr `--progress` NDJSON events for PaperForge HUD integration, `--zotero-collection` targeting (auto-creating missing collections in `v0.1.7`) with universal Zotero 6/7/8/10 Connector writeback, plus `--cancel-stdin` (graceful shutdown & browser/widget cleanup with exit code `130`) and `--no-config` (`PAPERFORGE_FETCH_NO_CONFIG=1`) for isolated CI/SDK runs.
  - Strict PDF/JATS identity and body verification (including bare PMID/PMCID JATS `<article-id>` verification, JATS front-title parsing, citation/work-type tie-breaking, and Springer Nature dual-endpoint OA fallback); honest 429/not-found classification; PMC PoW solve/retry; checkpointed batch `JobManager`; shared cookie jar + persistent browser session vault.
  - Single-instance manual-unlock prompt rendered by a native NSH glass widget on Windows (`paperforge-widget.exe`, bilingual Chinese/English via `PAPERFORGE_WIDGET_LANG=zh|en` or OS locale) with automatic HTML prompt fallback when the widget binary is absent.
  - PaperForge bundle export (`export-paperforge`, reusing serialized `PaperResult` `.jsonl` directly without re-fetching) and standalone JATS/HTML→PDF rendering (`render-pdf`).
  - Native zero-dependency MCP server supporting both `stdio` (`mcp`) and loopback Streamable HTTP (`mcp --http [127.0.0.1:18739]`).
- **Reliability boundaries**: network success depends on institution entitlement, publisher
  anti-bot behavior, API keys and publisher changes. The engine is designed to never turn
  a challenge, login page, empty JATS body or first-page preview into a successful result;
  failures are classified as structured statuses with `manual_download` next steps.
  `NOT_ENTITLED`, `NEEDS_LOGIN`, `BLOCKED_BY_HOST`, `RATE_LIMITED` and `VERIFY_REJECTED`
  have distinct outcomes and are covered by SDK error mapping.
- **Security note**: `data_dir` contains the session vault and browser profile/session
  state. Treat it as sensitive; on Windows `SessionVault` is encrypted at rest with
  the current user's DPAPI key (legacy plaintext files still load on first read); on
  other platforms it is a local file protected by directory permissions. Do not share `data_dir`,
  logs, or exported MCP/SDK metadata. API keys/cookies are never emitted in stdout JSON.
  Chrome sandboxing stays enabled by default (opt-in `PAPERFORGE_FETCH_BROWSER_NO_SANDBOX=1`
  only for containerized Linux environments).
- **Verification docs**: [benchmarks/](benchmarks/) contains reproducible harnesses and
  historical raw results; live-network results are environment-dependent and must be
  re-measured on the target campus network. Cross-platform CI workflow: `.github/workflows/ci.yml`.

## Installation

Install from GitHub Releases (with automatic local Cargo fallback inside a clone):

```powershell
# Windows (installs paperforge-fetch.exe + paperforge-widget.exe into ~/.local/bin)
.\scripts\install.ps1
# Or force a local release build from source:
.\scripts\install.ps1 -FromSource -AddToPath
```

```bash
# macOS / Linux
./scripts/install.sh
# Or build locally from source:
./scripts/install.sh --from-source
```

## Quickstart

```powershell
# Build release binary + native NSH manual prompt widget (Windows)
cargo build --release --features browser
cargo build --release --manifest-path nsh-widget/Cargo.toml
Copy-Item nsh-widget\target\release\paperforge-widget.exe target\release\paperforge-widget.exe

# 0. Interactive first-run setup (on TTY), school preset search (100+ universities), and diagnostics
.\target\release\paperforge-fetch.exe init
.\target\release\paperforge-fetch.exe schools ezproxy
.\target\release\paperforge-fetch.exe schools 浙大
.\target\release\paperforge-fetch.exe doctor --json

# 1. Start the long-lived daemon + Floating HUD (127.0.0.1:18737 / :18738)
.\target\release\paperforge-fetch.exe daemon --listen 127.0.0.1:18737 --ui-port 18738 --hud

# 2. Federated OA search & streaming / batch acquisition from .xlsx / .bib / .ris / DOIs
.\target\release\paperforge-fetch.exe search "rotator cuff tendon" --oa --limit 10
.\target\release\paperforge-fetch.exe fetch 10.1371/journal.pone.0000308 --jsonl --cancel-stdin
.\target\release\paperforge-fetch.exe batch --use-daemon --institution --ensure-pdf --input-file papers.xlsx --report-dir ./out/reports

# 3. Synthesize a standalone journal-typeset PDF & export a PaperForge import bundle
#    (reuses serialized PaperResult .jsonl directly without re-fetching)
.\target\release\paperforge-fetch.exe render-pdf article.xml --out article_journal.pdf
.\target\release\paperforge-fetch.exe export-paperforge --input results.jsonl --output-dir ./paperforge-bundle

# 4. Run native MCP server (stdio default, or loopback Streamable HTTP)
.\target\release\paperforge-fetch.exe mcp
.\target\release\paperforge-fetch.exe mcp --http 127.0.0.1:18739

# 5. Isolated CI/SDK invocation (ignores saved ~/.paperforge-fetch/config.env)
.\target\release\paperforge-fetch.exe --no-config doctor --json

# 6. Inspect session vault (zero secrets) or shut down daemon & managed browsers cleanly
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

# Native NSH prompt widget smoke tests (top-right, hover expand/collapse, drag, bottom-edge upward expansion)
cargo test --test manual_prompt_window -- --ignored --test-threads=1 --nocapture

# Repeatable real-network release validation (fixed manifest, fresh state per DOI)
python benchmarks/validate_release.py --exe target/release/paperforge-fetch.exe --repeats 3 --timeout 45 --out benchmarks/release-validation.json

# For verified full-text artifacts (PDF/HTML/JATS XML) without forcing PDF synthesis:
python benchmarks/validate_release.py --exe target/release/paperforge-fetch.exe --repeats 3 --timeout 45 --format-mode fulltext --out benchmarks/release-validation-fulltext.json

# Honest 50-DOI mock benchmark (Cold CLI, Warm Daemon, Cold Batch-50, Local Reuse, Warm Cache)
python benchmarks/run_benchmarks.py --exe target/release/paperforge-fetch.exe --mock-count 50

# Include live campus-network matrix, federated search, and JATS->PDF synthesis
python benchmarks/run_benchmarks.py --exe target/release/paperforge-fetch.exe --mock-count 50 --live
```

## Documents

- [CHANGELOG.md](CHANGELOG.md) — release history (`v0.1.1`–`v0.1.7`)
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
