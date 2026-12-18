# PaperForge-fetch — Rust Architecture

## 1. Shape

One standalone Rust package, split internally into a library and a thin CLI. No daemon in v1. PaperForge will call the CLI (JSONL in/out) first; a Rust library API is available for Rust hosts. This keeps integration simple and lets the benchmark decide whether a long-lived daemon is worth adding.

```
CLI / Rust API
     │
     ▼
Job coordinator (bounded queue, deadlines, cancellation)
     │
     ├── Local / Zotero index lookup ──► FOUND_LOCAL
     │
     ├── Resolver: OpenAlex / Crossref / Europe PMC / Unpaywall
     │        └── candidate list + entitlement hints
     │
     ├── Fast OA router (bounded race, stream to disk)
     │        ├── OpenAlex content API
     │        ├── Europe PMC / PMC
     │        ├── Unpaywall best OA
     │        └── Semantic Scholar / CORE / arXiv / bioRxiv / OSTI / Zenodo
     │
     ├── Publisher TDM lane (official keys, entitlement-aware)
     │
     ├── Real Chromium/CDP browser lane (serial, user session, human checks)
     │
     ├── Verifier (local PDF/XML validation + provenance)
     │
     └── Output: verified artifact + result; optional Zotero 10 writer; SQLite ledger
```

## 2. Package layout

Keep one crate initially; extra workspace crates are premature until a Rust host needs a stable split.

```
src/
  lib.rs              public API and result types
  main.rs             CLI entrypoint
  config.rs           config + env/keyring resolution
  domain.rs           Identifier, PaperRef, Candidate, Artifact, Status
  router.rs           job coordinator, race/cancel/fallback decisions
  providers/
    mod.rs            Provider/Candidate/Attempt contracts
    openalex.rs
    europepmc.rs
    unpaywall.rs
    repositories.rs   arXiv / bioRxiv / medRxiv / CORE / OSTI / Zenodo
    tdm/
      elsevier.rs
      wiley.rs
      springer.rs
  browser/
    mod.rs            optional feature-gated real Chromium lane
    chromium.rs       CDP/persistent profile/download capture
    obscura.rs        optional experimental lane; not default
  verify/
    mod.rs            magic, structure, pages, title/DOI matching
  zotero.rs           Zotero 10+ Local API writer
  ledger.rs           SQLite WAL state + attempt audit
  ratelimit.rs        host token buckets, circuit breakers, budgets
  cache.rs            metadata/negative cache (moka)
  http.rs             shared reqwest client(s), redirect/secret safety
  output.rs           JSONL events, CLI exit codes
docs/
  STRATEGY.md
  ARCHITECTURE.md
tests/
  fixtures/           malformed PDFs, challenge HTML, previews, JATS/XML
  integration/        mock HTTP server, timeout/cancellation, Zotero mock
```

`browser` is a Cargo feature (e.g. `browser-chromium`); the base OA/API build stays lean. `obscura` is not enabled by default and cannot be enabled without explicit config.

## 3. Rust stack (candidate baseline)

| Concern | Choice | Why |
|---|---|---|
| Async runtime | `tokio` | Mature async runtime; bounded channels, `JoinSet`, `Semaphore`, `select!`, cancellation |
| HTTP client | `reqwest` (hyper-based), `stream` + `json` + `gzip`/`brotli` | Connection pooling, HTTP/2, streaming bodies, TLS via rustls; use separate clients for API JSON and binary PDFs |
| TLS trust | `rustls` + OS/native roots | Works with institutional TLS interception/proxy roots; verify behavior on Windows first |
| Rate limiting | `governor` per-host quotas + custom host state | Token buckets without a global sleep; exact per-host limiter |
| Concurrency state | `dashmap` stable or small `parking_lot` maps | Host limits/circuit states; keep state small and in-process |
| Cache | `moka` | Async, bounded concurrency-safe metadata/negative cache |
| Persistent ledger | `rusqlite` (bundled SQLite) WAL, single writer actor | Low-frequency durable state; no per-request SQLite contention |
| Browser lane | `chromiumoxide` or direct CDP over a launched Chrome/Chromium | Real browser for SSO/WAF; persistent user-data-dir; download via Chrome download manager (not JS blob) |
| HTML extraction | `lol_html` / `scraper` | Extract `<meta name="citation_pdf_url">` safely; avoid regex HTML |
| XML | `quick-xml` | JATS/TEI/Elsevier XML fallback |
| PDF verification | `lopdf` + `pdf-extract`; `pdfium-render` only if benchmark shows need | Local page count/text; `spawn_blocking` + timeout; check licenses before shipping; avoid MuPDF AGPL |
| Hashing | `sha2` | Stream SHA-256 while writing |
| CLI/JSON | `clap`, `serde`, `serde_json` | JSONL event protocol for PaperForge |
| Errors/logs | `thiserror`, `tracing` | Typed results; structured redacted logs |
| Secrets | OS keyring and/or env vars (later match PaperForge auth store) | Never log or commit keys; never store keys in SQLite |

Do not build a generic crawler abstraction. Provider modules are concrete adapters with a small shared contract.

## 4. Core types and contracts

```rust
enum OutcomeStatus {
    FoundLocal, FetchedOa, FetchedTdm, FetchedBrowser,
    NeedsLogin, NotEntitled, NoOaVersion, BlockedByHost,
    RateLimited, VerifyRejected, Timeout, Unsupported,
}

struct PaperRef {
    doi: Option<String>, pmid: Option<String>, pmcid: Option<String>,
    arxiv_id: Option<String>, title: Option<String>, year: Option<u16>,
}

struct Candidate {
    provider: ProviderId,
    url: String,
    version: Option<Version>,          // Published | Accepted | Preprint
    expects_xml: bool,
    priority: u8,
    route_cost: CostHint,              // free / metered / requires_login
}

struct Artifact {
    path: PathBuf,
    sha256: String,
    bytes: u64,
    format: Format,                    // Pdf | JatsXml
    version: Option<Version>,
    source: ProviderId,
    verification: Verification,
}

struct Attempt {
    provider: ProviderId,
    url_redacted: String,
    status: AttemptStatus,
    http_status: Option<u16>,
    elapsed_ms: u64,
    bytes: u64,
    reason: String,
}
```

Public result:

```json
{
  "schema": 1,
  "doi": "10.xxxx/...",
  "status": "FETCHED_OA",
  "artifact": {"path": "...", "sha256": "...", "bytes": 123456, "format": "pdf", "version": "published"},
  "source": "openalex",
  "attempts": [],
  "next_action": null
}
```

Keep `next_action` machine-readable for UI (`login`, `open_url`, `request_author`, `retry_later`, `configure_openalex_key`). This is how PaperForge avoids vague spinners.

## 5. Concurrency, timeout, and race design

### Per-job coordination

- Tokio multi-thread runtime, fixed worker tasks; bounded `mpsc` input queue; each paper is a task with a `CancellationToken`.
- Global and per-host `Semaphore` guards; per-host `governor` quota. A request must acquire both host slot and global slot.
- Per-paper automated deadline via `tokio::time::timeout` around the entire automated route plan (provisional 30s).
- Route calls are `tokio::select!` raced only across **independent OA candidates** (up to 3); first candidate that passes the verifier wins; `abort`/cancel the rest.
- Do not race browser lane against API lane: browser is expensive/stateful and stays serial.
- Any `429`/`Retry-After` updates the host limiter; any active challenge updates circuit state and cancels queued work for that host.

### Streaming downloads

- Never buffer a whole PDF in RAM. Use `response.bytes_stream()`; write to `output_dir/.tmp/<sha256>.part` in 64 KiB chunks; update SHA-256 incrementally; enforce byte cap and global download deadline.
- Check first bytes early for `%PDF-` (or XML start for XML route); abort immediately if wrong.
- On complete, fsync/close, run verifier in `spawn_blocking` with a CPU semaphore and bounded timeout; then atomically rename into place.
- On any error/cancel, delete `.part`; no stale files attach to Zotero.

### Verification costs

- Parse only structural metadata and first 2 pages; never run OCR in this engine.
- Cache verification by `(sha256, verifier_version)` so repeated same file is O(1).
- Reject mismatch before storing provenance as successful.

## 6. Rate limiting, budgets, and circuit breakers

Use three independent mechanisms:

1. **In-memory token buckets per host** (`governor`) initialized from conservative defaults; update from response hints (`Retry-After`, `X-RateLimit-*`).
2. **Persistent circuit state in SQLite** (`host_state`): transitions on block/429/auth failure; read at startup and honor across runs. Hot path reads in-memory state; SQLite writes only on state transitions, not every request.
3. **Job budgets**: max cost (`max_cost_usd`), max attempts, per-paper deadline, per-host daily request cap (optional).

Provider-specific initial limits are configurable; start from published limits and be more conservative (e.g. OpenAlex keyed 30 req/s but default app budget lower; Springer direct ~1 req/s; no parallel publisher browser requests). A 429 with `Retry-After` is honored exactly; do not cap below server request unless policy requires.

Failure classification before retry:

- `401/403` + challenge markers → `BLOCKED_BY_HOST` (cooldown 24h), no retry.
- `429` or `503` with `Retry-After` → `RATE_LIMITED`; stop/retry once only if job still has budget.
- `403` plain + entitlement info → `NOT_ENTITLED`; no retry.
- `5xx`/network error → one conservative retry within route deadline.
- Never auto-retry `VERIFY_REJECTED` or `NEEDS_LOGIN`.

## 7. Provider implementation notes

### OpenAlex

- Resolve by DOI/ID; use singleton API (free); inspect `has_content.pdf`, `content_urls.pdf`, `best_oa_location`, `ids`.
- Stream from content URL with API key. Check cost headers; before paid downloads ensure job `max_cost_usd` allows it. `HEAD` is free and can preflight.
- If 429 reason `daily_budget`, set credential/budget status and stop paid calls; surface `configure_openalex_key`/`budget_exhausted`, never loop.

### Europe PMC / PMC

- Query by DOI, extract PMCID/full-text flags.
- Prefer PDF render; if challenge HTML returned, classify `BLOCKED_BY_HOST` (not `NO_OA`). Optionally use Europe PMC JATS XML when allowed by caller.

### Unpaywall

- Require contact email; inspect `oa_locations` sorted by version preference; choose direct `url_for_pdf` first, then landing page with `citation_pdf_url`.
- No credential bypass; treat 404/no OA as negative cache.

### Repositories/preprints

- arXiv/bioRxiv/medRxiv/OSTI/CORE/Zenodo adapters; label version (`preprint` vs `accepted`).
- Respect each host's rate limit; bioRxiv/arXiv need slow pacing.

### Publisher TDM

- Keys read from env/keyring; never forwarded across host redirects (use explicit redirect policy and strip secret headers for cross-host redirect).
- Check content type/PDF magic and entitlement indicators; Elsevier preview pages/first-page-only PDF rejected.
- XML fallback only if explicitly allowed and verified body text exists.

### Browser lane (real Chromium)

- Launch installed Chrome/Chromium via CDP with dedicated `--user-data-dir` under app state dir; visible for login/challenge; loopback-only CDP.
- Persistent profile: user logs in interactively; session reused until expiry. No password storage in engine.
- Use real Chromium download directory: set download behavior via CDP, click deterministic publisher adapter selector, wait for complete file in temp download dir; verify; atomic move.
- For unknown pages, only extract `meta[name=citation_pdf_url]` / final URL and return `NEEDS_LOGIN` or open URL in browser; do not run an LLM agent loop as primary.
- On challenge/CAPTCHA/403: stop host, record cooldown, return `BLOCKED_BY_HOST`; never solve. If user solves in visible window, mark host session refreshed and resume only after explicit action.

### Obscura (optional spike only)

- Behind a separate feature/config flag, never default.
- Not usable for publisher PDFs via browser download events; if evaluated, only landing-page JS resolution out of band; capture URL/cookies and use HTTP client only where policy permits.
- Benchmark simple pages against Chromium; reject if compatibility/security is worse.

## 8. Zotero 10+ writer

- Base URL `http://localhost:23119/api/`; check `/api/` and `Zotero-API-Version`.
- Reads need no key; writes require user grant:
  - `POST /api/local/authorize` with `appName`; user dialog; store key only if user selected remember; handle 401/403/429.
  - Read and persist `Zotero-Server-ID`; send it on every write; handle 412 by discarding partitions and re-fetching.
  - Never compare local versions with Web API versions. Partition any cached item versions by server ID.
- Create parent item first (or match existing by DOI/extra/identifier), then upload attachment using the 3-phase local upload flow; files <4 GB; verify returned item/attachment keys.
- Add to collection only after attachment succeeds; surface partial state for retry.
- Zotero 7–9 / Local API disabled: write PDF to configured inbox folder, return `ZOTERO_MANUAL_ATTACH`; never touch `zotero.sqlite`.

## 9. Persistence, logging, privacy

SQLite tables (WAL, busy timeout, synchronous NORMAL where appropriate):

- `jobs` (id, input hash, started/finished, status, summary)
- `attempts` (job_id, paper_key, provider, url_redacted, http, elapsed_ms, bytes, status, reason, created_at)
- `host_state` (host, cooldown_until, reason, updated_at)
- `negative_cache` (key, provider, status, expires_at)
- `artifacts` (sha256, path, bytes, verification_json, provenance_json)

Rules:

- Paths only under configured output dir; reject path traversal.
- Secrets never enter SQLite/logs; redact query params (`api_key`, `key`, `token`) and authorization headers.
- Browser profile dir owner-only; cookies are credentials; no cloud sync of profile.
- Logs structured via `tracing`; no PDF contents/abstracts in logs by default.

## 10. CLI / PaperForge integration contract

v1 commands:

```
paperforge-fetch fetch --input papers.jsonl --output-dir out --jsonl
paperforge-fetch check <DOI> --json
paperforge-fetch doctor --json
paperforge-fetch pending --json
paperforge-fetch bench --manifest bench.jsonl --report bench-report.json
```

- `fetch` accepts DOI/PMID/PMCID/JSON objects; emits one JSON event per paper (progress + final); exits nonzero only for infrastructure/config failures, not for per-paper `NOT_ENTITLED`/`NO_OA`.
- `--dry-run` performs metadata/entitlement/candidate planning only; no paid calls and no file writes.
- Idempotency key: normalized DOI + output policy; rerunning skips already verified artifacts unless `--force`.
- PaperForge integration (Python/plugin) invokes the binary with a temp JSONL file and reads events; it maps `artifact.path`/status into its own UI; no second knowledge store.
- Add a long-lived `serve`/daemon only if concurrent clients or shared rate-limit coordination demand it after benchmark.

## 11. Test and benchmark architecture

- **Mock server** (local axum/hyper or tiny test server) serving fixtures: valid PDF, wrong PDF, truncated PDF, login HTML with 200, first-page preview, 429 with `Retry-After`, 503, slow trickle body, redirect to other host, challenge HTML.
- **Unit tests**: URL/DOI normalization, failure classification, token bucket/circuit breaker, verifier title/DOI matching, redaction, Zotero client using mock HTTP (with Server-ID/401/412/3-phase upload).
- **Integration tests**: race first-verified cancels losers; deadline cancels hung route; no retry on 403/challenge; atomic rename/cleanup; Zotero fallback on older version.
- **Benchmark harness**: local mock throughput (1000 PDFs, bounded memory), then real 100-DOI corpus; collect p50/p95/TTFB/RSS/CPU/cost to JSON + Markdown; compare baselines from `docs/STRATEGY.md`.
- **Acceptance gates** are defined in `docs/STRATEGY.md`; no integration into PaperForge before benchmark and Zotero isolated test pass.

## 12. Phased delivery

1. **Phase 1 — OA core (smallest useful engine)**: config/types/ledger, OpenAlex + Europe PMC + Unpaywall, streaming downloader, verifier, CLI JSONL, mock tests, benchmark harness.
2. **Phase 2 — Publisher/entitlement**: TDM adapters, entitlement precheck, circuit breaker tuning, real Chromium browser lane with manual login and test fixtures; evaluate target publishers.
3. **Phase 3 — Zotero 10 + PaperForge adapter**: Local API writer, isolated Zotero test, CLI contract with PaperForge, benchmark report.
4. **Phase 4 — optional experiments**: Obscura compatibility/throughput spike; only promote if benchmark beats Chromium on target pages and does not violate constraints.

## 13. Implementation status (2026-12-16)

Phase 1 is implemented: `src/router.rs` (local hit, staged OA resolution, bounded race, cancellation, streaming, verification, ledger), `src/providers/{openalex,europepmc,unpaywall,tdm}.rs`, `src/verify/mod.rs`, `src/ledger.rs`, `src/ratelimit.rs`, CLI/API in `src/main.rs` and `src/lib.rs`. Phase 2/3 core is also implemented: `src/providers/tdm.rs` (Elsevier/Wiley/Springer candidates; router injects auth headers, strips credentials on redirect, maps TDM 401/403, rejects Elsevier first-page preview), feature-gated `src/browser.rs` (`chromiumoxide`, real Chrome/Chromium persistent profile, login/challenge detection, PDF URL extraction; compile with `--features browser`), and `src/zotero.rs` (Local API probe/authorize, item creation, 3-phase attachment upload, collection add). Unit + mock-server integration tests pass with `cargo test`; browser-feature tests pass with `cargo test --features browser`. Provider base URLs are configurable via `PAPERFORGE_FETCH_*_BASE`; CLI/JSONL contract is in `docs/PAPERFORGE-INTEGRATION.md`. Live publisher/Zotero E2E and the 100-DOI benchmark rerun with OpenAlex credentials remain.

## 14. Open questions to settle before coding each phase

- Which exact environment variables/OS keyring does the user want for OpenAlex/TDM keys?
- Which target publishers/institutions are in the first benchmark set, and is there an existing library proxy/SSO profile to test with user consent?
- Is JATS XML fallback in v1, or PDF-only first?
- Which Chromium binary/channel should the browser lane use on the user's Windows machine (installed Chrome vs bundled Chromium)?
- What output directory/inbox and Zotero collection mapping should be the default for PaperForge integration?
