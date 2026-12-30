# SDK Integration Contract

PaperForge-fetch is an independent Rust tool, but its **official external integration layer is `PaperForge-sdk`**:

- Repository: https://github.com/LLLin000/PaperForge-sdk
- SDK / protocol version: `PaperForge-sdk v0.3.1` / protocol `0.1.0`
- Tool version: `paperforge-fetch v0.1.7`
- Protocol docs: `PaperForge-sdk/docs/protocol.md`
- JSON Schema: `PaperForge-sdk/protocol/paperforge-protocol-0.1.0.schema.json`

The SDK does **not** link this crate internally; it invokes the `paperforge-fetch`
binary and parses its machine-readable JSON/JSONL outputs.

## Mandatory rules for future development

1. **Expose user-facing capabilities through the CLI contract.** New externally useful
   commands, flags, JSON fields, status values, or artifacts must be documented in
   `docs/SDK.md` and added to the `PaperForge-sdk` fetch adapter
   (`src/adapters/fetch.rs`), protocol docs, and tests.
2. **Preserve the existing contract.** Keep `--version`, command names, flags,
   `--json`/`--jsonl` shapes, status strings, exit-code meanings, and artifact fields
   stable. Additive fields are preferred; breaking changes require a coordinated
   SDK/protocol version bump.
3. **Keep stdout machine-only in machine modes.** `--json` emits one JSON object;
   `--jsonl` emits one JSON object per line incrementally as each paper completes.
   Reports, progress messages, and diagnostics belong on stderr.
4. **Never print secrets.** Do not expose cookies, tokens, passwords, or session vault
   contents in stdout/JSON/events/metadata.
5. **Version independently.** `tool_version` reported by the SDK comes from
   `paperforge-fetch --version`; SDK/protocol versions are independent.
6. **Do not add a second SDK inside this repo.** The developer-facing SDK lives only in
   `PaperForge-sdk`; this repo owns fetch runtime and CLI behavior. The MCP server
   (`stdio` and loopback `--http`) is a separate surface and must not replace the CLI contract.

## Global flags & cancellation protocol

- **`--no-config`** (global flag, also honored via `PAPERFORGE_FETCH_NO_CONFIG=1`):
  Skips loading `~/.paperforge-fetch/config.env` so SDK/CI callers can run isolated
  from host user preferences. Config loading happens strictly on the main thread
  before spawning the Tokio runtime.
- **`--cancel-stdin`** (supported on `fetch`, `batch`, `search`, `render-pdf`,
  `export-paperforge`):
  Watches stdin on a dedicated reader thread for a line equal to `cancel`
  (case-insensitive, trimmed). On cancellation, `paperforge-fetch` aborts in-flight
  work via a shared `CancellationToken`, runs graceful `fetcher.shutdown().await`
  (cleaning up managed/standalone Chrome process trees), closes any active manual
  unlock prompt window, and exits with **exit code `130`**.
  The SDK probes `--help` lazily and maps exit code `130` to `SdkError::Cancelled` /
  `STATUS_CANCELLED`.

## Current SDK 0.1.0 contract (`PaperForge-sdk v0.3.1`)

Tool name: `fetch`. Operations:

- Core: `fetch.search`, `fetch.fetch`, `fetch.render_pdf`, `fetch.export_paperforge`, `fetch.doctor`
- Extended: `fetch.batch`, `fetch.jobs`, `fetch.sessions`, `fetch.unlock`, `fetch.schools`, `fetch.export_citations`

### `fetch.search`

```text
paperforge-fetch [--no-config] search <query> --json [--year-from N] [--year-to N] [--oa]
  [--journal ...] [--author ...] [--sources a,b] [--sort ...] [--limit N] [--out file]
  [--cancel-stdin]
```

- stdout: one JSON object with `query`, `total_estimated`, `elapsed_ms`, `source_stats`,
  `hits`.
- SDK metadata carries `query`, `total_estimated`, `elapsed_ms`, `source_stats`, `hits`.
- SDK may write `search.json` into `output_dir` (`search_results_json`) and exposes
  `--out` as `identifier_queue`.

### `fetch.fetch`

```text
paperforge-fetch [--no-config] fetch <identifiers...> [--input file] [--output-dir dir]
  [--dry-run] [--browser] [--interactive] [--manual-timeout-secs N]
  [--ensure-pdf] [--filename-template ...] [--report-dir ...] [--zotero-attach]
  [--zotero-collection <name-or-key>] [--institution] [--use-daemon] [--daemon-addr ...]
  [--progress] [--cancel-stdin] --jsonl
```

- `--zotero-collection` (alias `--collection`): targets a Zotero collection during
  `--zotero-attach` writeback via the universal Zotero 6/7/8/10 Connector API (and
  auto-creates the collection when missing as of `v0.1.7`).
- `--progress`: emits structured machine-readable NDJSON progress events on **stderr**
  for host HUD progress bars (keeping stdout strictly reserved for `PaperResult` JSONL).

- stdout: one `PaperResult` JSON object per line, **streamed and flushed incrementally**
  as each paper finishes (or check objects with `--dry-run`).
- SDK treats each line as a progress event result and collects `metadata.results`.
- Result fields available to hosts include `doi`, `pmid`, `pmcid`, `arxiv_id`, `input`,
  `status`, `message`, `source`, `attempts`, `telemetry`, `manual_action`,
  `manual_download`, `source_failures`, `agent_hint`, and `format_info`.
- Success statuses: `FOUND_LOCAL`, `FETCHED_OA`, `FETCHED_TDM`, `FETCHED_INSTITUTION`,
  `FETCHED_BROWSER`. All success → `succeeded`; mix → `partial`; none → `failed`.
- Failure mapping: `NOT_ENTITLED` → `not_entitled`; `NEEDS_LOGIN` / `MANUAL_REQUIRED` /
  `MANUAL_TIMEOUT` / `CHALLENGE` → `manual_required`; `NO_OA_VERSION` →
  `no_oa_version`; `BLOCKED_BY_HOST` → `blocked_by_host` (retryable); `RATE_LIMITED` →
  `rate_limited`; `TIMEOUT` → `timeout`; `NETWORK_ERROR` → `network_error`;
  `VERIFY_REJECTED` → `verification_failed`; `UNSUPPORTED` → `unsupported`; unknown →
  `provider_error`. `manual_download.summary` is exposed as `error.remediation`.
- Artifacts extracted from `artifact` (`path`, `sha256`, `bytes`, `format`, `source`,
  `verification`) and `format_info` (`synthesized_pdf_path`, `canonical_json_path`,
  `fulltext_md_path`, `si_paths`).
- Machine modes keep stdout free of diagnostics; `paperforge-fetch` writes warnings and
  progress diagnostics to stderr. `manual_download` is retained on failures (including
  `NOT_ENTITLED` and host cooldowns) so hosts can show the next legal action.

### `fetch.batch`

```text
paperforge-fetch [--no-config] batch [<file> | --input-file <file>] [--resume <job_id>]
  [--job-id id] [--name label] [--output-dir dir] [--report-dir dir]
  [--browser] [--interactive] [--institution] [--ensure-pdf] [--zotero-attach]
  [--zotero-collection <name-or-key>] [--use-daemon] [--daemon-addr ...]
  [--progress] [--cancel-stdin] --jsonl
```

- stdout: streams one `PaperResult` JSON object per line as each batch item completes
  (identical schema and artifact/status mapping as `fetch.fetch`).
- Accepts both positional `<file>` and `--input-file` (alias `--input`).

### `fetch.jobs`

```text
paperforge-fetch [--no-config] jobs <list|status|pause|resume|cancel|retry-failed>
  [--job-id id] [--use-daemon] [--daemon-addr ...] --json
```

- stdout: JSON array of persisted batch job summaries (`list`) or a single job summary
  object (`status`, `pause`, `resume`, `cancel`, `retry-failed`).

### `fetch.sessions`

```text
paperforge-fetch [--no-config] sessions [--local] [--daemon-addr ...] --json
```

- stdout: `SessionStatusReport` JSON exposing WebVPN/campus health, browser launch/active
  counts, and vault scope summaries with zero raw cookies or passwords.

### `fetch.unlock`

```text
paperforge-fetch [--no-config] unlock [--action-id id] [--doi doi] [--url url]
  [--channel browser|webvpn|publisher_sso] [--timeout-secs N]
  [--use-daemon] [--daemon-addr ...] --json
```

- stdout: JSON unlock outcome object. Confirmed `NOT_ENTITLED` items are rejected with
  0 browser launches.

### `fetch.schools`

```text
paperforge-fetch [--no-config] schools [query] --json
```

- stdout: JSON array of matching `SchoolPreset` objects from the embedded 100+ school
  catalog merged with any user overrides in `<data_dir>/schools.json`. Supports bilingual
  Chinese/English/abbreviation/domain/gateway-kind queries.

### `fetch.export_citations`

```text
paperforge-fetch [--no-config] export-citations [<identifiers...>] [--input file]
  [--job-id id] [--format bib|ris|csl|enw] [--out path]
```

- Writes formatted citations to `--out` (printing the output path) or prints citation text
  to stdout when `--out` is omitted.

### `fetch.render_pdf`

```text
paperforge-fetch [--no-config] render-pdf <target> --json [--out path]
  [--browser-pdf] [--cancel-stdin]
```

- stdout: JSON object with `path`, `filename`, `engine`, `sha256`, `bytes`,
  `verification`.
- SDK artifact role: `generated_pdf`.

### `fetch.export_paperforge`

```text
paperforge-fetch [--no-config] export-paperforge <identifiers...> [--input file]
  [--job-id id] [--out-dir dir | --output-dir dir] [--no-copy] [--no-md]
  [--browser-pdf] [--cancel-stdin] --json
```

- When `--input` points to a `.jsonl` file of serialized `PaperResult` objects (e.g.
  from `fetch --jsonl`), `export-paperforge` reuses those results directly without
  re-fetching.
- stdout: JSON object with `schema`, `bundle_dir`, `manifest_path`, `count`,
  `ready_count`, `synthesized_pdf_count`, `items`, `skipped`.
- SDK artifacts: `paperforge_bundle`, `paperforge_manifest`, per-item `source_document`,
  `source_pdf` / `generated_pdf`, `canonical_json`, `markdown`, `ocr_payload`,
  `supplementary`.
- Zero exported items is reported as `provider_error`.

### `fetch.doctor`

```text
paperforge-fetch [--no-config] doctor --json
```

- stdout: doctor report JSON with `ok`, `version`, config fields, and explicit
  `data_dir_ok`, `data_dir_error`, `output_dir_ok`, `output_dir_error`,
  `ledger_ok`, `ledger_error`, plus optional runtime readiness fields:
  - `browser_detected` (`bool`)
  - `browser_executable` (`string | null`)
  - `widget_available` (`bool`)
  - `widget_path` (`string | null`)
- `ok` reflects core directory + ledger health (`data_dir_ok && ledger_ok && output_dir_ok`)
  while browser and native widget readiness are exposed separately as optional capabilities.
- Fresh installations create `data_dir` (and nested parents) before opening SQLite;
  creation failures are reported in `data_dir_error` / `ledger_error`.
- Non-zero exit on failing checks; the SDK still parses the report and returns
  `failed` with `config_error` and report details.

### Interactive Browser Auth Helpers (`webvpn-login`, `publisher-login`)

Available when built with `--features browser` (included in all 4 official release targets):

```text
paperforge-fetch [--no-config] webvpn-login [--timeout-secs 300] [--browser-executable path] [--profile-dir dir] [--headless]
paperforge-fetch [--no-config] publisher-login <URL> [--publisher name] [--timeout-secs 300] [--browser-executable path] [--profile-dir dir] [--json]
```

- `webvpn-login`: opens a real Chrome window for one-time university WebVPN sign-in, saves the gateway ticket cookie into the protected session vault (DPAPI-encrypted on Windows), and notifies any running daemon to reload auth.
- `publisher-login` (alias `browser-login`): opens a real Chrome window for a publisher portal login and persists session cookies into the vault; with `--json` emits a zero-secret status object on stdout.
- Neither command ever prints cookies, passwords, or raw session tokens to stdout/stderr.

## Change checklist

When changing this repo's CLI/JSON contract:

- [ ] Update `docs/SDK.md` and the matching section in `PaperForge-sdk/docs/protocol.md`
      and JSON Schema if the envelope changes.
- [ ] Update `PaperForge-sdk` adapter (`src/adapters/fetch.rs`) and its tests.
- [ ] Run this repo's tests (`cargo test` / `cargo test --features browser` as appropriate)
      and `PaperForge-sdk` `cargo test` / `cargo clippy --all-targets -- -D warnings`.
- [ ] Confirm `paperforge-fetch --version` still reports the runtime version correctly.
