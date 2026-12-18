# PaperForge-fetch — verified acquisition + performance report (2026-12-16)

## 1. Final verified OA result (60 OA-flagged DOI manifest)

Final confirmation output: `benchmarks/out-verified/` (56 verified files: 32 PDF, 14 HTML full text, 10 JATS XML)
Results: `benchmarks/results-verified-oa.jsonl`

| Manifest category | Total | Verified full text | Remaining |
|---|---:|---:|---|
| `cached_oa` | 30 | **30** | 0 |
| `oa_repository` | 30 | **26** | 4 |
| **OA total** | **60** | **56** | 4 |
| `closed` | 40 | 0 | needs institutional VPN/subscription (not attempted here) |

The 26 `/ 30` repository results include 12? no — final formats overall: 32 PDF, 14 HTML, 10 XML. Previously blocked cases now work via:
- OpenAlex all `locations` (not only `best_oa_location`);
- HTML landing fallback (`<article>/<main>` verification) and generic PDF URL extraction from inline JS/data attributes;
- repository bitstream download URLs (`/bitstreams/.../download`, `/bitstream/...pdf`);
- DSpace/Radboud-style referer propagation (`Referer` + cookie store);
- NCBI PMC sequential path: JATS XML first, then paced HTML reader fallback only when publisher withholds `<body>`;
- per-host unified pacing (`pmc.ncbi.nlm.nih.gov` 1.5 s, `eutils` 600 ms, `www.ebi.ac.uk` 1 s), preventing metadata calls from bursting past the download pacing.

### Remaining 4 OA-repo items (not automatically downloadable as valid full text)
1. `10.1016/s1058-2746(96)80067-x` — Elsevier redirecting landing page; no accessible OA PDF/full-text body.
2. `10.1002/biot.201100294` — Newcastle repository has metadata only (figshare `files: []`); Wiley page is a challenge/paywall.
3. `10.1111/j.1600-0838.2010.01164.x` — RVC Worktribe repository returns a browser/Cloudflare challenge; needs real interactive browser session.
4. `10.2106/jbjs.rvw.19.00039` — downloaded author PDF fails title verification (not the target article); no trustworthy OA full text found.

The 40 `closed` DOIs have no OA copy in OpenAlex/Unpaywall; they require institution access / VPN / TDM keys (or library document delivery). They are the next phase, not a downloader-retry problem.

## 2. Performance changes and measured results

Implemented:
- **Stat-keyed local verification cache** in SQLite (`local_cache` table: path + size + mtime_ns + sha256 + verification JSON). Unchanged verified files are recognized without re-reading or re-parsing the PDF/XML/HTML.
- Single-read verification (`Document::load_mem`; in-memory verify for local cache misses) and hash computed in the same blocking pass.
- Newly finalized downloads are cached immediately for future local hits.
- Batch concurrency is configurable (`PAPERFORGE_FETCH_BATCH_CONCURRENCY`, default 8); global concurrency configurable (default 16); verification semaphore raised to 8.
- SQLite pragmas added (`cache_size=-64000`, `temp_store=MEMORY`, WAL + `synchronous=NORMAL`).
- Canonical URL dedupe (http/https + trailing slash) prevents duplicate provider attempts.
- Per-host pacing overrides prevent duplicate/metadata hosts from bypassing stricter download spacing.

Measured on this Windows machine:

| Benchmark | Before | After |
|---|---:|---:|
| 24 existing verified PDFs, local batch | **418 ms** | **208 ms** first pass (cache fill) |
| same 24 PDFs, warm cache | — | **65 ms** CLI total (about 6.4× vs before) |
| 56 verified local files, warm in-process `fetch_many` | — | **6.3–6.7 ms** (~0.11–0.12 ms/file) |
| 60 OA manifest confirmation, 56 local hits + 4 network failures (paced batch 4) | — | **15 s** total |

A literal 10,000× speedup is not physically achievable for the whole pipeline: process startup (~55–60 ms on this machine), network/TLS latency, and publisher/PMC rate limits dominate. The internal per-file review path is now ~0.12 ms (stat + SQLite lookup) instead of re-reading/parsing each PDF (roughly 17 ms/file before); warm CLI is bounded by OS process startup. For fresh downloads, actual speed is controlled by the remote host rate limits, which we deliberately keep to avoid challenges and bans.

## 3. Remaining boundary
- 4 OA repository items above require either interactive browser verification or are not available as valid full text.
- 40 closed items require institutional VPN / TDM credentials (next phase).
- Browser-assisted lane remains feature-gated (`--features browser`); no CAPTCHA/WAF bypass was implemented.
