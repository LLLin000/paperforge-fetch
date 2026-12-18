# PaperForge-fetch — Complete Strategy

> Scope: standalone engine to acquire full-text PDFs for medical literature, later integrated with PaperForge and Zotero. This document is a decision baseline, not a claim of mathematical optimality. Every choice below has an evidence trail and a benchmark gate; the engine must be revised if measurements or official APIs show better options.

## 1. Product goal

Make full-text acquisition feel **fast, predictable, and honest**:

- Return local hits immediately; make no network request when the PDF is already local or in Zotero.
- Get accessible open-access (OA) PDFs with as few round trips as possible.
- When access needs an institutional session, use the user's real browser session once, then reuse it without automating challenge bypass.
- When a paper cannot be acquired, say why within a bounded time and offer the next legitimate action: institutional login, library document delivery, author request, or OA watch.
- Never save a PDF that has not been verified.

The hard problem is not raw HTTP speed. It is **avoiding wasted work** (wrong routes, repeated logins, futile retries, host cooldown storms) while preserving coverage from legitimate sources.

## 2. Non-goals and compliance boundary

Not in scope:

- Bypassing paywalls, login walls, CAPTCHAs, Cloudflare/Akamai/DataDome challenges, rate limits, or license seats.
- Sharing institutional credentials or persisting another person's cookies.
- A generic web crawler or a search/discovery engine.
- Replacing Zotero as the bibliographic library or editing Zotero's SQLite database.
- Cloud OCR; PaperForge/PaperForge-ocr owns downstream extraction.

Why this matters technically as well as legally:

- Cloudflare's bot detection combines heuristics, JavaScript/headless detection, and an ML model using request, session, and browser signals: <https://developers.cloudflare.com/bots/concepts/bot-detection-engines/>.
- Akamai detects transparent header/version anomalies, active checks, and behavioral signals: <https://techdocs.akamai.com/cloud-security/docs/detection-methods>.
- DataDome's Device Check collects client/environment signals and challenges suspected automation: <https://docs.datadome.co/docs/device-check>.
- Elsevier may block a session or an entire IP range when content protection detects suspicious automation: <https://www.elsevier.support/sciencedirect/answer/why-did-i-receive-a-content-protection-alert-email>.
- Springer Nature TDM policy limits direct content downloads to about 1 request/second and provides higher bandwidth only through an API key: <https://www.springernature.com/gp/researchers/text-and-data-mining>.
- Wiley requires TDM to use a Wiley-approved API/Crossref route with rate limits: <https://onlinelibrary.wiley.com/library-info/resources/text-and-datamining>.

The engine must treat publisher anti-bot controls and institutional licenses as boundaries, not as obstacles to defeat.

## 3. Source ladder

Priority is ordered by **speed × legitimacy × low friction**, not by trying every possible site.

| Priority | Layer | Sources | Role | Evidence / notes |
|---:|---|---|---|---|
| 0 | Local + Zotero | Local output dir, Zotero 10 Local API | Return immediately; no network | Zotero Local API is local and fast; writes require user-granted key: <https://www.zotero.org/support/dev/web_api/v3/local_api> |
| 1 | Official OA caches/APIs | OpenAlex content API, Europe PMC/PMC, Unpaywall, Semantic Scholar, CORE, arXiv, bioRxiv/medRxiv, OSTI, Zenodo | Fast path for legally downloadable OA | OpenAlex: ~82M works, ~92M PDFs, ~155 TB; `has_content.pdf` + `content_urls`; content API ~$0.01/file and free budget $1/day ≈ 100 PDFs; single-work lookup and `HEAD` are free: <https://help.openalex.org/access/fulltext/> <https://help.openalex.org/access/example-costs/> |
| 2 | Publisher TDM APIs | Elsevier, Wiley, Springer Nature, plus Crossref TDM links where applicable | Highest-quality version of record when the user/institution is entitled | Use API keys and institutional entitlement; never prefer web scraping over an entitled TDM API. |
| 3 | Authenticated publisher browser | Real Chromium/Chrome via CDP with a persistent, user-owned profile | Last automated resort for pages that expose no API/OA copy and require the user's real session | Visible login once; human completes any challenge; one tab per publisher; no CAPTCHA automation. |
| 4 | Human handoff | Library resolver/OpenURL, document delivery/ILL, author request, OA alert | The correct ending for unentitled or blocked papers | Return an actionable result; do not keep retrying. |

### OpenAlex specifics

Use OpenAlex as the first OA cache lookup when possible:

1. Resolve DOI → work (`has_content`, `content_urls`, `best_oa_location`, `ids`).
2. Only use the content endpoint when `has_content.pdf` is true; do not equate `has_fulltext` with a downloadable PDF.
3. Use an API key (a free key gives a $1/day budget and 30 req/s). Keyless calls share a $0.10/day network budget and can already be exhausted on a campus IP. See <https://help.openalex.org/api/authentication/>.
4. `HEAD` before download when useful; content downloads are metered. Track cost against `max_cost_usd` and optionally fetch `/rate-limit` (free).
5. Content files retain their original copyright/license; `best_oa_location.license` is only a signal. Do not assume all cached PDFs are CC-licensed.
6. Do not implement OpenAlex archive sync; the official CLI handles large batches (bandwidth-bound, roughly 20k–50k files/hour on a fast home connection): <https://help.openalex.org/access/cli/>.

### Europe PMC / PMC

- Use Europe PMC search/metadata to obtain PMCID and full-text availability; prefer open PDF render when available.
- Do not treat a JavaScript challenge HTML page as "no PDF"; distinguish `challenge`, `no_pdf`, and `unavailable`.
- If PDF is blocked but JATS XML is legitimately available, optionally return XML as a clearly labeled fallback; the primary product contract is still PDF unless caller opts in.

### Publisher TDM APIs

- APIs are contract-bound and rate-limited. Honor every `Retry-After` and response header; do not invent a fixed global limiter.
- Elsevier TDM may return a first-page-only PDF for non-entitled requests; detect it by response metadata/page count and discard it, optionally use XML only if the request contract permits.
- Springer direct page policy is ~1 req/s; API keys unlock higher limits (policy says 150 req/min for subscribers).
- A user without API keys must not silently fall back to scraping if the publisher's policy requires TDM API access for bulk use.

### Browser lane

- Use real installed Chromium/Chrome, visible when needed, with a dedicated user-data-dir; do not read the user's everyday Chrome profile implicitly.
- Login is a user action. The engine can open the login page and wait, but cannot capture passwords or solve MFA/challenges.
- One tab / one request at a time per publisher host; strict pacing; never retry a challenge.
- The browser lane is serial by nature. Keep it out of the OA fast path.

### Obscura decision

Obscura is a fast, Rust/V8/CDP headless engine, but it is **not** a v1 default provider:

- No browser download manager: `Page.setDownloadBehavior` is a no-op; `page.pdf()` is a raster print, not the publisher's PDF: <https://github.com/h4ckf0r0day/obscura/blob/main/crates/obscura-cdp/src/domains/page.rs#L1709>.
- Stealth mode explicitly does not handle Cloudflare interactive challenges, DataDome/Akamai active challenges, CAPTCHAs, or IP rate limiting: <https://github.com/h4ckf0r0day/obscura/blob/main/docs/Configure-stealth-and-proxies.md>.
- It persists cookies/localStorage but not IndexedDB; some SSO flows and complex Web APIs are incomplete relative to Chromium: <https://github.com/h4ckf0r0day/obscura/blob/main/docs/Persist-cookies-and-storage.md>.
- It is still `0.2.x` with active development. It may be evaluated as an experimental, optional fast-parsing lane after benchmark, but must not be the only browser or used for SSO/WAF-protected sites.

## 4. Entitlement-first and coverage strategy

Before any download attempt:

1. **Local/Zotero lookup**: match by DOI, PMID, PMCID, title+year as fallback; check stored attachments. Return local file immediately.
2. **Metadata resolution**: DOI → OpenAlex/Crossref/Europe PMC; normalize identifiers and candidate versions.
3. **Entitlement hint**: if an institutional resolver/holdings source is configured, record whether the item is likely entitled. Do not spend a browser attempt on an item known to be unentitled.
4. **Candidate ranking**: OA cached PDF > OA repository/publisher PDF > accepted/preprint (clearly labeled) > TDM > browser page. Prefer version of record when quality is equal; never hide that a file is a preprint.
5. **Human option**: for `not_entitled` or `no_oa_version`, produce a library resolver link and a document-delivery/author-request hint.

### Coverage expectations

- OA cache/API layers will cover a large share of open-access papers quickly.
- TDM and institutional browser coverage depends entirely on the user's actual subscriptions and license seats.
- Some papers will have no accessible copy. That outcome must be fast and explicit, not retried indefinitely.
- There is no "100% download" claim.

## 5. Fail-fast failure taxonomy

Every result has one canonical status:

| Status | Meaning | Automatic action |
|---|---|---|
| `FOUND_LOCAL` | File already in local output/Zotero | Return path; no network |
| `FETCHED_OA` | Verified OA PDF from cache/repository | Return artifact + provenance |
| `FETCHED_TDM` | Verified publisher TDM PDF | Return artifact + provenance |
| `FETCHED_BROWSER` | Verified PDF from the user's authenticated browser | Return artifact + provenance |
| `NEEDS_LOGIN` | Session missing/expired; login flow required | Prompt one visible browser login; resume or queue |
| `NOT_ENTITLED` | Institutional/entitlement check or publisher says no access | Give resolver/ILL/author options; no retry loop |
| `NO_OA_VERSION` | No lawful OA copy found | Give author/OA-watch options; no browser retry |
| `BLOCKED_BY_HOST` | CAPTCHA/Cloudflare/Akamai/active protection | Stop host requests; cooldown (6–24h); user may open once |
| `RATE_LIMITED` | 429/503 with Retry-After | Respect `Retry-After`; pause host; optional one transient retry |
| `VERIFY_REJECTED` | Downloaded file is wrong/supplement/truncated/login page/preview | Delete temp file; try next candidate; never attach |
| `TIMEOUT` | Global or per-route deadline exceeded | Return timeout; optional background retry only if explicitly configured |
| `UNSUPPORTED` | No known route for this publisher/identifier | Give manual resolver link |

Rules:

- **No retry** on `BLOCKED_BY_HOST`, `NOT_ENTITLED`, `NO_OA_VERSION`, or `VERIFY_REJECTED`.
- **At most one retry** on transient network/5xx/429 when `Retry-After` is present and budget allows.
- Negative results are cached with TTL (metadata 7 days; no-OA 24–72 hours; host block managed by circuit breaker). A user-triggered "retry now" bypasses cache once.
- A per-paper automated deadline is bounded (provisional default: 30 seconds; no browser lane); browser login/challenge waiting is separate, user-visible, and never blocks the whole batch.
- No background retry storm: if a scheduled retry is offered, it is one-shot, visible in `pending`, and disabled by default.

## 6. Speed and rate-limit strategy (provisional defaults)

These are hypotheses to validate in Phase 0, not immutable constants:

| Control | Provisional default | Rationale |
|---|---|---|
| Per-paper automated deadline | 30 s | Surface failures quickly; cancellation frees workers |
| OA direct fetch timeout | 8–10 s per route | Avoid one slow repository holding the race |
| Browser navigation timeout | 30 s | Matches existing tools; user challenge wait separate |
| Global concurrent download jobs | 8–16 | Bounded memory and socket usage; tune by benchmark |
| Per-host download concurrency | 2–4 for APIs; 1 for publishers/browser | Respect host capacity; no burst storm |
| Host rate limiting | `governor` token bucket + adaptive config | Per-host, not a single global sleep |
| Max simultaneous candidate routes per paper | 3 | Enough to hide tail latency without waste |
| Retry policy | 0 on semantic failures; ≤1 on transient | Predictable latency; avoids amplification |
| Circuit breaker | 6 h for 429; 24 h for active challenge | Shared persistent host state; user can reset |
| OpenAlex cost guard | `max_cost_usd` per process/job; default $1.00 (free-key daily allowance); set 0 to disable metered calls | Never exceed the configured usage cap; never hide spend |

Concurrency rules:

- Launch independent fast OA candidates only when they are genuinely independent and likely to yield a PDF; race them and cancel losers once a verified file arrives.
- Do not open multiple browser tabs or run multiple browser workers against the same publisher.
- Persist host circuit state in SQLite; keep hot-path token buckets/limiters in-memory in one process. If multiple processes need shared budget, a single coordinator/daemon is added later, not per-request SQLite locks.
- Do not use sleep-based "human timing" or stealth mechanics; use published limits and polite backoff.

## 7. Verification and provenance

A file is accepted only after local verification (no cloud OCR):

1. `%PDF-` magic bytes; reject HTML/JSON even with HTTP 200.
2. Parse structure/pages; reject truncated, 0-page, or obviously one-page preview files on routes that can return previews.
3. Extract first 1–2 pages locally if text exists:
   - match normalized title (threshold/token logic) and/or DOI/PMCID/arXiv ID;
   - reject Supporting Information headings and login/abstract/preview pages.
4. Scanned PDFs with no text layer: accept only from trusted publisher/TDM routes with the expected page count; mark `needs_ocr` or `unverified_scan`; do not silently accept unreadable scans from untrusted aggregators.
5. Record provenance: source/provider, URL at fetch time, HTTP status, retrieval timestamp, version (`published`/`accepted`/`preprint`/`unknown`), bytes, SHA-256, verification verdict.
6. Atomic write: download to `.part`, verify, then rename to final path. Never overwrite an existing verified attachment silently.

## 8. Rate limits and source-specific notes

- **OpenAlex**: free key 30 req/s; new free accounts spend the first $1 at ~$0.10 per 5 minutes; keyless requests share a network budget with campus users. Read `X-RateLimit-*` headers; honor 429/`Retry-After`; stop when budget exhausted.
- **Crossref**: polite pool with contact email; keep concurrency and rate conservative; never send API keys across redirects.
- **NCBI/Europe PMC**: public rate limits differ by key; use conservative limits and backoff.
- **Springer Nature**: direct page ~1 req/s; API key higher limit (~150 req/min); two mechanisms are not to be combined to exceed contract limits.
- **Elsevier/Wiley**: use official TDM keys; follow license terms; detect entitlement/preview responses and fail over only to another legitimate route.

## 9. Benchmark plan (Phase 0)

No claim of speed or coverage before this test runs.

### Corpus

- 100 DOI/PMID items from the user's research domains (rotator cuff, tendinopathy, bone repair, biomaterials), plus a synthetic fixture set.
- Stratify: ~30 OA cached, ~30 OA repository/preprint, ~20 institutionally accessible, ~20 no lawful copy expected.
- Freeze the list and expected outcomes in a versioned file; do not tune route order on the test set after seeing results without recording a new run.

### Baselines to compare

- OpenAlex official CLI (bulk OA reference)
- `computron/fulltext-article-downloader`
- `drpwchen/paper-fetch`
- `jxtse/auto-paper-harvester`
- Obscura vs real Chromium on a small subset of landing pages (no institutional credentials shared; only user-authorized test session)
- Zotero Find Full Text / library resolver behavior as a manual baseline

### Metrics

- Verified success rate (overall and per source), false-PDF/wrong-version rate
- p50/p95 time-to-first-byte, time-to-verified-PDF, time-to-failure
- Human intervention rate, login rate, host-block/429 rate
- Bytes touched, CPU and peak RSS, toggled/provider costs
- Duplicate requests and retry amplification

### Acceptance gates before PaperForge integration

- Every attached PDF passed verification; zero known wrong PDFs.
- Failure returns a canonical status with an actionable next step within the automated deadline.
- No unsupported retries after block/entitlement failure; host cooldown works across restarts.
- Zotero 10 isolated test: user-authorized create item → attach PDF (3-phase upload) → add to collection → verify via local API; fallback for Zotero <10 never touches SQLite.
- Benchmark report committed to this repo with raw run metadata and commands.
- Security review: secrets never logged or stored in SQLite; browser profile and cookies isolated; no credential export.

## 10. Alternatives review: why this baseline

We do not claim “no better method exists.” We claim this is the best current evidence-backed baseline, and we will change it on measured evidence.

| Alternative | Why not chosen as the core now | What we adopt from it |
|---|---|---|
| Python multi-route downloaders (`fulltext-article-downloader`, `paper-fetch`, `auto-paper-harvester`, `reader`, `fetchpdf`) | Sequential blocking routes, multi-second/timeouts, thread pools, per-request SQLite pacing, no streaming-to-disk end-to-end; young projects with limited production evidence | Route ideas, entitlement precheck, verification rules, human-in-the-loop pending behavior, typed failures |
| OpenAlex official CLI (Python/aiohttp) | Excellent for bulk OA, but not an entitlement-aware multi-provider router; reads full PDFs into memory (`response.read()`), and its adaptive limiter does not actually resize the semaphore in the inspected code | OpenAlex content API, checkpointing, concurrency/budget measurements, official bulk baseline |
| LLM browser agents (`browser-use` and similar) | Slow, non-deterministic, unreliable for batch downloads; can hallucinate success; upstream tool docs themselves treat it as recovery-only | Optional human-assisted recovery only, never hot path |
| Obscura as default browser | No download manager; incomplete Web APIs/SSO persistence; explicitly no active anti-bot handling; `0.2.x` maturity | Benchmark candidate for fast simple-page parsing; never for SSO/WAF or as sole engine |
| Generic crawler framework (Crawlee/spider) | Adds crawl/session taxonomy not needed for DOI-first deterministic routes; entitlement/auth boundaries dominate | Use only if discovery/crawl is later added as a separate product |
| Zotero Web API / SQLite writing | Web API adds network dependency; SQLite mutation bypasses Zotero invariants | Zotero 10+ Local API with explicit user authorization; fallback to folder for older versions |
| Persistent daemon first | Extra operational state before benchmark data exists | Single-process CLI/library first; daemon only when shared cross-process state is needed |

“Best” here means: fastest _legitimate_ path to a verified PDF, explicit failure, bounded resource use, and no unsafe evasion.

## 11. What would make us revise the design

- A publisher provides a faster official bulk/full-text API with better coverage than direct OpenAlex/Europe PMC.
- Benchmark shows a different route order or concurrency level materially improves p95 without increasing blocks.
- Obscura becomes reliable for download capture and user session persistence, and passes target-site compatibility tests.
- Zotero API changes local authorization/version semantics.
- Chip/OS network stack or Rust TLS/HTTP crates offer measurable end-to-end improvements for our workload.
