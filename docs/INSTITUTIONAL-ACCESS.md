# Institutional Access, Multi-School WebVPN, Session Vault & Floating HUD Guide

Date: 2026-12-18 (`MegaSwarm v2`). Scope: lawful access to open-access and institutionally entitled scholarly content. PaperForge-fetch **never** bypasses CAPTCHAs, Cloudflare/Akamai/DataDome WAFs, or paywalls, and **never** stores user passwords.

> Related docs: [README.md](../README.md) · [PUBLISHER-ACCESS-REPORT.md](PUBLISHER-ACCESS-REPORT.md) · [PAPERFORGE-INTEGRATION.md](PAPERFORGE-INTEGRATION.md) · [SCANSCI-COMPARISON.md](SCANSCI-COMPARISON.md) · [PRODUCTIZATION-AUDIT.md](PRODUCTIZATION-AUDIT.md)

## 1. Architecture Overview

PaperForge-fetch uses an entitlement-aware, event-driven pipeline:

0. **Local Verified Reuse (`CacheTier::LocalReuse` / `WarmCache`)**: stat-keyed SQLite WAL verification ledger (`PRAGMA synchronous=NORMAL`, batched async writes) & in-memory `RwLock` hot index (0 network, 0 browser opens).
1. **50-DOI Bulk Metadata Prefetch & Channel Pre-Classification**: batch OpenAlex (`filter=doi:...`) + Crossref prefetch resolves metadata before racing and predicts channels (`OA_DIRECT`, `NEEDS_INSTITUTION`, `LIKELY_NOT_ENTITLED`, `UNKNOWN`).
2. **Concurrent OA + Official TDM + Dual Institutional Routes**:
   - OA fast APIs (`OpenAlex`, `Unpaywall`, `EuropePMC`, `NCBI PMC`, `arXiv`, `bioRxiv`/`medRxiv`, `DOAJ`, `CORE`, `OpenAIRE`) and official TDM APIs (`Elsevier`, `Wiley`, `Springer`).
   - Independent **`institution` (campus direct)** and **`institution_webvpn` (school WebVPN / proxy)** routes in `auto` mode, with HTTP/2 multiplexing and post-pacing semaphore acquisition.
3. **NCBI PMC JATS XML Fallback & Multi-Format Synthesis**: PMC PDF proof-of-work pages (`pmc_pow_interstitial`) never trigger host bans; the engine drops cleanly to `eutils efetch` JATS XML and optionally synthesizes a searchable journal-typeset PDF + `canonical.json` + `fulltext.md` + `blocks.raw.jsonl` (`--ensure-pdf`).
4. **Publisher-Grouped One-Shot Manual Unlock & Persistent Session**:
   - When automated routes hit a **solvable** access gate (institutional SSO, expired WebVPN ticket, MFA, or legitimate JS challenge), queued papers sharing the same canonical publisher/auth scope collapse into **one** `PublisherUnlockGroup` card in the HUD (`waiting_dois`).
   - Once the user signs in **once** inside the single persistent Chromium window (0 polling loops; waits via CDP navigation/lifecycle events), the session downloads & verifies the PDF/HTML, saves cookies into `SessionVault`, and **cascades all remaining queued DOIs on that publisher in parallel with 0 extra browser opens**.
   - **Strict `NOT_ENTITLED` / `VERIFY_REJECTED` boundary**: Elsevier `X-ELS-Status: LIMITED TO FIRST PAGE` / `NOT ENTITLED` terminates as `NOT_ENTITLED` (`0` browsers, `manual_action = None`), and paywall/abstract-only HTML pages (such as unsubscribed `"Purchase the article"` landing pages with nav boilerplate) are rejected by `verify_html_bytes`.

## 2. Onboarding Wizard, School Presets & Multi-School Gateways

Run `paperforge-fetch init` for an interactive first-run setup, `paperforge-fetch schools [query]` to browse built-in university presets (e.g. ZJU, Tsinghua, PKU, SJTU, generic CARSI/EZproxy), `paperforge-fetch config show|get|set`, or `paperforge-fetch doctor` for environment diagnostics.

`src/institution.rs` models campus-direct (`ProviderId::Institution`) and gateway (`ProviderId::InstitutionWebVpn`) routes independently.

### Supported Gateway Kinds (`PAPERFORGE_FETCH_WEBVPN_KIND`)

| Kind | Env / Config Setting | URL Rewriting & Behavior |
|---|---|---|
| `wrd` (default) | `PAPERFORGE_FETCH_WEBVPN_KIND=wrd` | Sangfor WRD/Wengine AES-128-CFB host encoding (ZJU `webvpn.zju.edu.cn` and generic WRD universities; `plain` or `query` URL style). Automatically **rejects** `vpn.zju.edu.cn` (aTrust portal, not WRD WebVPN) to prevent cookie mixing. |
| `ezproxy` | `PAPERFORGE_FETCH_WEBVPN_KIND=ezproxy` | Supports both `{base}/login?url={url_encoded}` and dashed-host `{host_dashed}` (`https://www-sciencedirect-com.ezproxy.example.edu/...`) templates. |
| `carsi` / `shibboleth` / `openathens` | `PAPERFORGE_FETCH_INSTITUTION_WAYFLESS_TEMPLATE` (or school preset) | Generates WAYFless SAML/IdP redirect URLs (`entityID` / `{target}`) for CARSI, Shibboleth, or OpenAthens login without storing passwords. |
| `custom` | `PAPERFORGE_FETCH_WEBVPN_KIND=custom` | Arbitrary template supporting `{base}`, `{url}`, `{url_encoded}`, `{host}`, and `{host_dashed}`. |

### Campus SOCKS5 / EasyConnect / aTrust & Explicit Cookie Import

- **SOCKS5 / HTTP Proxy Connector**: set `PAPERFORGE_FETCH_NETWORK_PROXY` (e.g. `socks5h://127.0.0.1:1080`) for campus VPN / aTrust / EasyConnect tunnels; enable self-signed campus gateway certs only explicitly when needed (`PAPERFORGE_FETCH_ALLOW_INSECURE_GATEWAY_TLS=1`).
- **Explicit Netscape `cookies.txt` Import**: users who sign in via their own desktop browser can explicitly import an exported Netscape `cookies.txt` file into `SessionVault` via CLI/API (`POST /api/auth/import-cookies`); PaperForge-fetch **never** reads external browser SQLite databases behind the user's back.

### Smart Fallback Without Gateway Poisoning

- **Per-publisher WebVPN egress block isolation**: when a publisher CDN blocks a WebVPN exit IP (e.g., Springer returning HTTP 406), `mark_publisher_webvpn_blocked` isolates **only** that publisher host, immediately falls back to campus-direct (`institution`), and **never** poisons WebVPN for other publishers (like Wiley).
- **Per-host batch circuit breaker**: consecutive `ip_blocked` / `429` responses pause **only** the affected host lane while unrelated publishers in a batch continue smoothly.
- **Elsevier CPE clarity**: detects campus vs. off-campus IP mismatches (`EGRESS_NOT_INSTITUTIONAL`) distinctly from true non-subscription (`NOT_ENTITLED`).

## 3. Personal Persistent Session & Cookie Vault (`src/session_vault.rs`)

Located by default at `<data_dir>/session-vault.json` (override with `PAPERFORGE_FETCH_SESSION_VAULT_FILE`):

- Stores **only** gateway tickets and publisher HTTP session cookies per school and per canonical publisher key.
- **Zero password storage**: password-like cookie keys are actively stripped before persistence; user passwords never enter the engine.
- **Atomic writes, restricted permissions & at-rest encryption**: temp file in the same directory + `0600` permissions on Unix + atomic rename. On Windows the payload is encrypted with the current user's DPAPI key (user-scoped, UI-forbidden); legacy plaintext vault files are read transparently and rewritten encrypted on the next mutation.
- **Secret redaction**: `Debug`, `SessionVaultSummary`, `SessionStatusReport`, CLI `sessions`, Daemon `SessionStatus`, MCP `session_status`, and Floating HUD APIs **never** output raw cookie or ticket values.
- **Automatic hot-reload**: file-stamp detection (`sync_if_changed`) plus explicit `DaemonRequest::ReloadAuth` / `POST /api/auth/reload` reloads updated sessions without restarting the daemon and clears stale negative/result caches.

## 4. Browser Lifecycle & Zero-Orphan Guarantee

Managed by `src/browser_manager.rs` + `src/browser.rs`:

- **At most 1 browser**: concurrent requests on the same DOI or publisher scope coalesce onto a single persistent-profile session (`browser_opens == 1` on initial unlock, `0` on subsequent papers or cascaded DOIs).
- **Idle auto-close**: closes the managed Chromium automatically after `PAPERFORGE_FETCH_BROWSER_IDLE_SECS` (default `30`s) and emits `browser_status: "idle_closed"`.
- **Thorough process-tree cleanup**: `close_browser` performs graceful CDP close -> wait -> kill -> OS process-tree kill (`taskkill /F /T /PID` on Windows, process-group/descendant kill on Unix) so **zero** orphan Chromium renderer/GPU/utility processes survive after timeouts, idle close, or `paperforge-fetch shutdown`.

## 5. Event-Driven Daemon, Batch FSM & Floating HUD (`src/daemon.rs`, `src/state_machine.rs`, `src/ui_server.rs`)

```powershell
# Start daemon (TCP JSONL on 127.0.0.1:18737, Floating HUD on 127.0.0.1:18738)
.\target\release\paperforge-fetch.exe daemon --listen 127.0.0.1:18737 --ui-port 18738 --hud

# Fetch or batch with universal input (.xlsx, .bib, .ris, .csv, Chinese DOIs, plain text) & --ensure-pdf
.\target\release\paperforge-fetch.exe batch --use-daemon --institution --ensure-pdf --input-file refs.xlsx --report-dir ./reports

# Resume/pause/inspect checkpointed FSM jobs or launch native stdio MCP server
.\target\release\paperforge-fetch.exe jobs list --daemon-addr 127.0.0.1:18737
.\target\release\paperforge-fetch.exe mcp

# Gracefully stop daemon, HUD server, and all managed browser process trees
.\target\release\paperforge-fetch.exe shutdown --daemon-addr 127.0.0.1:18737
```

### Daemon JSONL & Embedded Loopback HTTP/SSE (`127.0.0.1:18738`)

Strict loopback bind + `Host`/`Origin` anti-DNS-rebinding & anti-CSRF guards:
- **HUD UI Tabs (`/`, `/app.css`, `/app.js`)**: `Live` (drag-and-drop `.bib`/`.ris`/`.csv`/`.xlsx`/`.txt`, FSM Pause/Resume/Retry Failed/Cancel, throughput/ETA, publisher-grouped 1-shot unlock cards, `JATS→PDF` / `PaperForge Ready` badges, 1-click Citation & PaperForge export), `Search` (7-source federated discovery + availability badges), `Vault` (CARSI/WRD/EZproxy, `cookies.txt` import, Zotero config), and `Telemetry` (cold-vs-warm breakdown & unexpected events).
- **SSE (`GET /events`)**: zero-polling push of `event: snapshot` and live `event: runtime` envelopes (`manual_required`, `manual_started`, `manual_resolved`, `manual_timeout`, `manual_group_updated`, `browser_metrics`, `job_updated`, `paper_lifecycle`, `format_adapted`, `task_completed`, `webvpn_status`, `session_vault_status`, `host_cooldown`, `unexpected_event`).
- **REST APIs**: `GET /api/snapshot`, `GET /api/sessions`, `GET /api/health`, `POST /api/fetch`, `POST /api/search`, `POST /api/parse-input`, `POST /api/jobs/control`, `POST /api/export/citations`, `POST /api/export/paperforge`, `POST /api/render-pdf`, `POST /api/manual/start`, `POST /api/auth/reload`.

## 6. Honest Verification Status

- **Automated suites (`cargo test`: 182 passed, 0 failed; `cargo test --features browser`: 182 passed, 0 failed, 3 `#[ignore]` real-Chrome/network tests)**: covers 1-shot unlock + cascade, `MANUAL_TIMEOUT`, `NOT_ENTITLED` 0-browser guard, `VERIFY_REJECTED` paywall HTML rejection, coalescing + idle close + OS process-tree cleanup, HTTP/SSE `/events` + v2 HUD endpoints, multi-school WRD/CARSI/EZproxy (`{host_dashed}` & `login?url=`)/custom + aTrust guard, 50-DOI bulk prefetch, universal `.xlsx`/`.bib`/`.ris`/CJK input parser, PaperForge bundle + Tier A/B Journal PDF verification, Zotero MIME & `"DOI"` schema, FSM checkpoint reload, and 13-tool MCP JSON-RPC 2.0 server.
- **Real-Chrome lifecycle smoke (`smoke_real_chrome_one_shot_lifecycle`)**: verified locally (**1 passed, 0 failed**, 0 orphan Chrome/Edge processes).
- **Live campus verified (ZJU network, 2026-12-18, no TDM keys, `browser_enabled=false`)**: **8/16** publisher DOIs auto-fetched & strictly verified (`FETCHED_INSTITUTION` / `FETCHED_OA`, 0 browsers); **7/16** challenge/403 publishers cleanly returned `BLOCKED_BY_HOST` (`manual_solvable: true`, 0 uninvited browsers); **1/16** (Bone & Joint 2009 paywall+abstract page) honestly returned `VERIFY_REJECTED`; plus live 7/7 federated search (`3.15 s`) and live JATS→PDF synthesis (`27.9 ms`).
- **Not yet verified live**: non-ZJU EZproxy/CARSI live gateways, live paid TDM keys, live Zotero 10+ desktop attachment (`localhost:23119` offline during test run), and the remaining 2 `#[ignore]` real-Chrome tests (`browser::tests::smoke_real_chrome`, `smoke_real_chrome_pmc_pdf`).
