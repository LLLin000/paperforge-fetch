# PaperForge-fetch Agent Rules

## SDK Contract (mandatory)

`PaperForge-sdk` (https://github.com/LLLin000/PaperForge-sdk) is the official integration
layer for PaperForge-fetch. Read [`docs/SDK.md`](docs/SDK.md) before changing CLI
commands, flags, JSON/JSONL outputs, status values, exit codes, or artifact paths.

- Any externally visible capability must be exposed through the CLI JSON/JSONL contract
  and mirrored in the `PaperForge-sdk` fetch adapter, protocol docs, and tests.
- Consumers must not parse human-readable stdout or import internal Rust modules.
- Preserve `--version`, existing commands/flags/JSON fields/status values; breaking
  changes require a coordinated SDK/protocol version bump.
- Keep stdout machine-only in `--json`/`--jsonl` modes; diagnostics, reports, and
  progress belong on stderr. Never print credentials, cookies, or session secrets.
- The native MCP server (`paperforge-fetch mcp`) is a separate surface; the SDK contract
  is the CLI/JSON boundary documented in `docs/SDK.md`.

## Key References

- `docs/SDK.md` — SDK 0.1.0 external contract and change checklist.
- `docs/PAPERFORGE-INTEGRATION.md` — PaperForge bundle contract.
- `docs/ARCHITECTURE.md` — acquisition source ladder and internals.
