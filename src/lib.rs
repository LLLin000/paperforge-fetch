//! PaperForge-fetch library API.
//!
//! # Stable Façade
//!
//! Downstream callers should prefer the curated top-level re-exports
//! ([`Config`], [`Fetcher`], [`PaperRef`], [`PaperResult`], [`FetchOptions`],
//! [`OutcomeStatus`], [`FetchError`], [`Result`], etc.) and the documented
//! public modules below.
//!
//! # Internal Plumbing Modules
//!
//! Lower-level runtime/transport modules (`browser`, `browser_manager`, `http`,
//! `ledger`, `providers`, `ratelimit`, `ui_server`) remain `pub` for workspace
//! binaries and integration tests, but are `#[doc(hidden)]` and not covered by
//! semver stability guarantees.
#![cfg_attr(test, allow(clippy::field_reassign_with_default))]

// --- Public API modules ---

/// Configuration loading, environment overrides, and default paths.
pub mod config;
/// Local loopback daemon server and JSONL IPC client.
pub mod daemon;
/// Core domain models (`PaperRef`, `PaperResult`, `FetchOptions`, `OutcomeStatus`, etc.).
pub mod domain;
/// Structured error type (`FetchError`) and `Result` alias.
pub mod error;
/// Real-time runtime event bus and state snapshot types.
pub mod events;
/// Citation and report exporters (BibTeX, RIS, CSL-JSON, EndNote, Markdown/CSV).
pub mod export;
/// Format adaptation (HTML/JATS XML to searchable PDF) and PaperForge bundle export.
pub mod format_adapter;
/// Flexible identifier and bibliography input parsing (DOI, PMID, PMCID, arXiv, BibTeX, RIS).
pub mod input_parser;
/// Institutional campus-direct / WebVPN authentication and school preset catalog.
pub mod institution;
/// Model Context Protocol (MCP) server over stdio and loopback HTTP.
pub mod mcp;
/// Core multi-lane paper acquisition router (`Fetcher`).
pub mod router;
/// Multi-source academic literature search (OpenAlex, PubMed, Europe PMC, Crossref, arXiv).
pub mod search;
/// Encrypted/local session cookie vault for reusable institutional & publisher auth.
pub mod session_vault;
/// Persistent batch job state machine (pause/resume/cancel/retry-failed).
pub mod state_machine;
/// Strict full-text verification for PDF, JATS XML, and HTML artifacts.
pub mod verify;
/// Local Zotero integration client.
pub mod zotero;

// --- Internal / plumbing modules (kept `pub` for binaries & integration tests; unstable) ---

#[doc(hidden)]
pub mod browser;
#[doc(hidden)]
pub mod browser_manager;
#[doc(hidden)]
pub mod http;
#[doc(hidden)]
pub mod ledger;
#[doc(hidden)]
pub mod providers;
#[doc(hidden)]
pub mod ratelimit;
#[doc(hidden)]
pub mod ui_server;

// --- Curated top-level façade re-exports ---

pub use config::Config;
pub use domain::{
    Artifact, Attempt, AttemptStatus, CacheTier, Candidate, FetchOptions, Format,
    FormatAdaptationInfo, JobSummary, ManualActionHint, ManualDownloadGuide, ManualUnlockRequest,
    OutcomeCategory, OutcomeStatus, PaperRef, PaperResult, PendingManualAction, ProviderId,
    RouteCost, SessionHealthEntry, SessionStatusReport, SourceFailure, TaskTelemetry, Verification,
    Version,
};
pub use error::{FetchError, Result};
pub use router::{CheckResult, Fetcher};
