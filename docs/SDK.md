# SDK Integration Contract

PaperForge-fetch is an independent Rust tool, but its **official external integration layer is `PaperForge-sdk`**:

- Repository: https://github.com/LLLin000/PaperForge-sdk
- SDK / protocol version: `0.1.0` (tag `v0.1.0`)
- Protocol docs: https://github.com/LLLin000/PaperForge-sdk/blob/v0.1.0/docs/protocol.md
- JSON Schema: https://github.com/LLLin000/PaperForge-sdk/blob/v0.1.0/protocol/paperforge-protocol-0.1.0.schema.json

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
   `--jsonl` emits one JSON object per line (results or check objects). Reports,
   progress messages, and diagnostics belong on stderr.
4. **Never print secrets.** Do not expose cookies, tokens, passwords, or session vault
   contents in stdout/JSON/events/metadata.
5. **Version independently.** `tool_version` reported by the SDK comes from
   `paperforge-fetch --version`; SDK/protocol versions are independent.
6. **Do not add a second SDK inside this repo.** The developer-facing SDK lives only in
   `PaperForge-sdk`; this repo owns fetch runtime and CLI behavior. The MCP server is a
   separate surface and must not replace the CLI contract.

## Current SDK 0.1.0 contract

Tool name: `fetch`. Operations: `fetch.search`, `fetch.fetch`, `fetch.render_pdf`,
`fetch.export_paperforge`, `fetch.doctor`.

### `fetch.search`

```text
paperforge-fetch search <query> --json [--year-from N] [--year-to N] [--oa]
  [--journal ...] [--author ...] [--sources a,b] [--sort ...] [--limit N] [--out file]
```

- stdout: one JSON object with `query`, `total_estimated`, `elapsed_ms`, `source_stats`,
  `hits`.
- SDK metadata carries `query`, `total_estimated`, `elapsed_ms`, `source_stats`, `hits`.
- SDK may write `search.json` into `output_dir` (`search_results_json`) and exposes
  `--out` as `identifier_queue`.

### `fetch.fetch`

```text
paperforge-fetch fetch <identifiers...> [--input file] [--output-dir dir]
  [--dry-run] [--browser] [--interactive] [--manual-timeout-secs N]
  [--ensure-pdf] [--filename-template ...] [--report-dir ...] [--zotero-attach]
  [--collection ...] [--institution] [--use-daemon] [--daemon-addr ...] --jsonl
```

 - stdout: one `PaperResult` JSON object per line (or check objects with `--dry-run`).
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
 - Machine modes must keep stdout free of diagnostics; `paperforge-fetch` writes
   warnings/progress diagnostics to stderr. `manual_download` is retained on failures
   (including `NOT_ENTITLED` and host cooldowns) so hosts can show the next legal action.

### `fetch.render_pdf`

```text
paperforge-fetch render-pdf <target> --json [--out path] [--browser-pdf]
```

- stdout: JSON object with `path`, `filename`, `engine`, `sha256`, `bytes`,
  `verification`.
- SDK artifact role: `generated_pdf`.

### `fetch.export_paperforge`

```text
paperforge-fetch export-paperforge <identifiers...> [--input file] [--job-id id]
  [--out-dir dir] [--no-copy] [--no-md] [--browser-pdf] --json
```

- stdout: JSON object with `schema`, `bundle_dir`, `manifest_path`, `count`,
  `ready_count`, `synthesized_pdf_count`, `items`, `skipped`.
- SDK artifacts: `paperforge_bundle`, `paperforge_manifest`, per-item `source_document`,
  `source_pdf` / `generated_pdf`, `canonical_json`, `markdown`, `ocr_payload`,
  `supplementary`.
- Zero exported items is reported as `provider_error`.

### `fetch.doctor`

```text
paperforge-fetch doctor --json
```

 - stdout: doctor report JSON with `ok`, `version`, config fields, and explicit
   `data_dir_ok`, `data_dir_error`, `output_dir_ok`, `output_dir_error`,
   `ledger_ok`, `ledger_error`.
 - Fresh installations must create `data_dir` (and nested parents) before opening SQLite;
   creation failures are reported in `data_dir_error` / `ledger_error`.
 - Non-zero exit on failing checks; the SDK still parses the report and returns
   `failed` with `config_error` and report details.

## Change checklist

When changing this repo's CLI/JSON contract:

- [ ] Update `docs/SDK.md` and the matching section in `PaperForge-sdk/docs/protocol.md`
      and JSON Schema if the envelope changes.
- [ ] Update `PaperForge-sdk` adapter (`src/adapters/fetch.rs`) and its tests.
- [ ] Run this repo's tests (`cargo test` / `cargo test --features browser` as appropriate)
      and `PaperForge-sdk` `cargo test` / `cargo clippy --all-targets -- -D warnings`.
- [ ] Confirm `paperforge-fetch --version` still reports the runtime version correctly.
