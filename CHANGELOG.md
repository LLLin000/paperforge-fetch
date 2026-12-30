# Changelog

All notable changes to `paperforge-fetch` are documented in this file.

## [0.1.7] - 2026-12-28

### Fixed
- JATS XML `<front>` title parsing and citation/work-type title tie-breaking during metadata resolution.
- Zotero Connector writeback now auto-creates target collections when `--zotero-collection` does not yet exist.
- Honest HTTP `429` (`RATE_LIMITED`) and `not-found` classification without masking upstream responses.

## [0.1.6] - 2026-12-28

### Fixed
- Verify bare PMID and PMCID JATS XML `<article-id>` tags during strict artifact verification.

## [0.1.5] - 2026-12-27

### Fixed
- Resolved QA P1–P3 security, TDM routing, batch checkpoint state, JATS reference extraction, and hygiene issues.

## [0.1.4] - 2026-12-26

### Added
- Springer Nature dual-endpoint OA fallback.
- Universal Zotero 6/7/8/10 Connector writeback support.

## [0.1.3] - 2026-12-25

### Added
- `--zotero-collection` targeting on `fetch` / `batch`.
- Structured machine-readable `--progress` NDJSON stderr events for PaperForge HUD integration.

## [0.1.2] - 2026-12-21

### Added
- Cross-platform 4-target release workflow (`linux-x64`, `macos-arm64`, `macos-x64`, `windows-x64` with `paperforge-widget.exe`).
- Hardened Windows `icacls` output suppression and daemon/export CLI contracts.

## [0.1.1] - 2026-12-20

### Added
- CLI ergonomics (`init`, `schools` with 197 bilingual university presets), streaming `--jsonl`, `--cancel-stdin` (exit `130`), `--no-config`, native NSH glass manual unlock widget, MCP stdio & loopback Streamable HTTP server, and CI/installers.
