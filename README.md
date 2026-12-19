# PaperForge-fetch

Standalone, entitlement-aware, fail-fast Rust full-text acquisition engine for **PaperForge** (built in a single native binary with zero Python/Node runtime required). Official external integration layer: [PaperForge-sdk](https://github.com/LLLin000/PaperForge-sdk) (Rust, protocol `0.1.0`); see [docs/SDK.md](docs/SDK.md) for the CLI/JSON contract and mandatory change rules. Combines 7-source federated search, universal `.xlsx`/`.bib`/`.ris`/CJK DOI ingestion, parallel OA/TDM/institutional routing, strict artifact verification, lossless JATS XML/HTML → searchable journal-typeset PDF synthesis, Zotero 10+ writeback, an embedded HTTP/SSE Floating HUD, and a native stdio MCP server — while strictly respecting copyright, institutional access boundaries, and honest telemetry.

## Current release status (v0.1.0)

- **Repository**: `paperforge-fetch v0.1.0`, Rust 2021; official external boundary is
  [PaperForge-sdk](https://github.com/LLLin000/PaperForge-sdk) / protocol `0.1.0`
  ([docs/SDK.md](docs/SDK.md)).
- **Build and automated checks** (Windows x64, local reproducible run):
  - `cargo test --offline --tests`: **209 passed, 0 failed, 2 ignored** (170 unit + 39 integration + native NSH widget smoke tests)
  - `cargo test --offline --tests --features browser`: **209 passed, 0 failed, 4 ignored**
  - `cargo clippy --all-targets --features browser -- -D warnings` and `cargo fmt --check`:
    clean; both enforced in CI
  - Fresh-install coverage: `doctor --json` creates a missing nested `data_dir` and passes
    `data_dir_ok` / `ledger_ok`; ledger open creates parent directories and propagates errors
  - 1000-paper incremental checkpoint/restart soak test passes
  - SDK `cargo test --offline`: **17 passed** (1 mapping unit + 10 adapter + 5 protocol +
    1 real-binary contract with `PAPERFORGE_FETCH_BIN`)
  - `cargo build --release --features browser` and `cargo build --release --manifest-path nsh-widget/Cargo.toml`
    succeed; the manual-unlock prompt is rendered by the native NSH widget (`paperforge-widget.exe`)
    and the browser feature is only needed for the publisher browser / optional Chrome HUD fallback
- **Release validation** (fixed 60-DOI OA manifest, fresh state, browser/institution disabled,
  45s harness timeout, **strict success = successful status + verified artifact + PDF on disk**):
  **3 repeats = 180 runs, 131 verified results (72.8%, 95% CI 65.9%–78.8%)**, repeats
  **43/46/42** (71.7% / 76.7% / 70.0%), **0 harness timeouts**, 2 internal `TIMEOUT` statuses,
  all-sample P50 **3.88s**, P95 **9.58s**. Per-DOI: **41/60 always success, 14/60 always fail,
  5/60 flapping; 46/60 (76.7%) succeeded at least once in 3 runs; 54/60 had stable status.**
  Failure classes: `BLOCKED_BY_HOST` 29, `VERIFY_REJECTED` 13, `NEEDS_LOGIN` 4, `TIMEOUT` 2,
  `NETWORK_ERROR` 1; 9 `VERIFY_REJECTED` rows still carry `manual_download.reason_kind=login_required`
  (classification mismatch tracked in `status_manual_reason_crosstab`);
  see `benchmarks/release-validation.json`.
- **Core capabilities**: federated search; universal input parsing; streaming candidate
  race with OpenAlex/Unpaywall/Europe PMC/NCBI/Springer/publisher-direct routes; strict
  PDF/JATS identity and body verification; PMC PoW solve/retry; checkpointed batch
  `JobManager`; shared cookie jar + persistent browser session vault; single-instance
  manual-unlock prompt rendered by a native NSH (Native Shell) glass widget that is draggable,
  auto-expands on hover, expands upward near the bottom edge, pins only via its pin button;
  PaperForge bundle export/JATS→PDF rendering; MCP server.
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
- **Verification docs**: [benchmarks/](benchmarks/) contains reproducible harnesses and
  historical raw results; live-network results are environment-dependent and must be
  re-measured on the target campus network. CI workflow: `.github/workflows/ci.yml`.

## Quickstart

```powershell
# Build release binary + native NSH manual prompt widget
cargo build --release --features browser
cargo build --release --manifest-path nsh-widget/Cargo.toml
Copy-Item nsh-widget\target\release\paperforge-widget.exe target\release\paperforge-widget.exe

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
