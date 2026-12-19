//! PaperForge-fetch library API.
#![cfg_attr(test, allow(clippy::field_reassign_with_default))]

pub mod browser;
pub mod browser_manager;
pub mod config;
pub mod daemon;
pub mod domain;
pub mod error;
pub mod events;
pub mod export;
pub mod format_adapter;
pub mod http;
pub mod input_parser;
pub mod institution;
pub mod ledger;
pub mod mcp;
pub mod providers;
pub mod ratelimit;
pub mod router;
pub mod search;
pub mod session_vault;
pub mod state_machine;
pub mod ui_server;
pub mod verify;
pub mod zotero;

pub use config::Config;
pub use domain::{
    Artifact, Attempt, AttemptStatus, CacheTier, Candidate, FetchOptions, Format,
    FormatAdaptationInfo, JobSummary, ManualActionHint, ManualUnlockRequest, OutcomeCategory,
    OutcomeStatus, PaperRef, PaperResult, PendingManualAction, ProviderId, RouteCost,
    SessionHealthEntry, SessionStatusReport, SourceFailure, TaskTelemetry, Verification, Version,
};
pub use error::{FetchError, Result};
pub use router::{CheckResult, Fetcher};
