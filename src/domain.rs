//! Core domain types shared by the CLI, providers, verifier, and Zotero writer.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
pub struct PaperRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pmid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pmcid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arxiv_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
}

impl PaperRef {
    /// Parse a CLI identifier (DOI/PMID/PMCID/arXiv), or a free-form title prefixed with `title:`.
    pub fn parse_input(input: &str) -> crate::error::Result<Self> {
        let raw = input.trim();
        if raw.is_empty() {
            return Err(crate::error::FetchError::InvalidInput(
                "empty identifier".into(),
            ));
        }
        let lower = raw.to_ascii_lowercase();
        let mut paper = PaperRef {
            input: Some(raw.to_string()),
            ..Default::default()
        };

        if let Some(rest) = raw.strip_prefix("title:") {
            let title = rest.trim();
            if title.is_empty() {
                return Err(crate::error::FetchError::InvalidInput("empty title".into()));
            }
            paper.title = Some(title.to_string());
            return Ok(paper);
        }

        let normalized = raw
            .strip_prefix("https://doi.org/")
            .or_else(|| raw.strip_prefix("http://doi.org/"))
            .or_else(|| raw.strip_prefix("https://dx.doi.org/"))
            .or_else(|| raw.strip_prefix("http://dx.doi.org/"))
            .or_else(|| raw.strip_prefix("doi:"))
            .or_else(|| raw.strip_prefix("DOI:"))
            .unwrap_or(raw)
            .trim();

        if normalized.starts_with("10.") && normalized.contains('/') {
            paper.doi = Some(normalized.to_ascii_lowercase());
            return Ok(paper);
        }

        if let Some(rest) = lower.strip_prefix("pmid:") {
            paper.pmid = Some(rest.trim().to_string());
            return Ok(paper);
        }
        if let Some(rest) = lower.strip_prefix("pmcid:") {
            paper.pmcid = Some(rest.trim().to_string());
            return Ok(paper);
        }
        if let Some(rest) = lower.strip_prefix("arxiv:") {
            paper.arxiv_id = Some(rest.trim().to_string());
            return Ok(paper);
        }
        if raw.starts_with("PMC") && raw[3..].chars().all(|c| c.is_ascii_digit()) {
            paper.pmcid = Some(raw.to_string());
            return Ok(paper);
        }
        if !raw.is_empty() && raw.chars().all(|c| c.is_ascii_digit()) {
            paper.pmid = Some(raw.to_string());
            return Ok(paper);
        }

        Err(crate::error::FetchError::InvalidInput(format!(
            "unrecognized identifier: {raw}"
        )))
    }

    /// Stable key for local/ledger lookup.
    pub fn key(&self) -> String {
        if let Some(doi) = &self.doi {
            return format!("doi:{}", doi.to_ascii_lowercase());
        }
        if let Some(pmid) = &self.pmid {
            return format!("pmid:{pmid}");
        }
        if let Some(pmcid) = &self.pmcid {
            return format!("pmcid:{}", pmcid.to_ascii_lowercase());
        }
        if let Some(arxiv) = &self.arxiv_id {
            return format!("arxiv:{arxiv}");
        }
        if let Some(title) = &self.title {
            let mut hasher = Sha256::new();
            hasher.update(title.to_ascii_lowercase().trim().as_bytes());
            return format!("title:{}", hex::encode(&hasher.finalize()[..8]));
        }
        "unknown".to_string()
    }

    /// Safe filename stem for the output PDF.
    pub fn safe_filename(&self) -> String {
        let base = if let Some(doi) = &self.doi {
            doi.clone()
        } else if let Some(pmid) = &self.pmid {
            format!("pmid-{pmid}")
        } else if let Some(pmcid) = &self.pmcid {
            pmcid.to_ascii_lowercase()
        } else if let Some(arxiv) = &self.arxiv_id {
            format!("arxiv-{arxiv}")
        } else {
            self.title.clone().unwrap_or_else(|| self.key())
        };
        let mut out: String = base
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        if out.len() > 120 {
            out.truncate(120);
        }
        if out.is_empty() {
            out = "paper".to_string();
        }
        out
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ProviderId {
    Local,
    #[serde(rename = "openalex")]
    OpenAlex,
    #[serde(rename = "europepmc")]
    EuropePmc,
    #[serde(rename = "ncbi_pmc")]
    NcbiPmc,
    Unpaywall,
    SemanticScholar,
    Core,
    Arxiv,
    Biorxiv,
    Medrxiv,
    Osti,
    Zenodo,
    Elsevier,
    Wiley,
    Springer,
    PublisherDirect,
    Institution,
    InstitutionWebVpn,
    Browser,
    Obscura,
}

impl ProviderId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::OpenAlex => "openalex",
            Self::EuropePmc => "europepmc",
            Self::NcbiPmc => "ncbi_pmc",
            Self::Unpaywall => "unpaywall",
            Self::SemanticScholar => "semantic_scholar",
            Self::Core => "core",
            Self::Arxiv => "arxiv",
            Self::Biorxiv => "biorxiv",
            Self::Medrxiv => "medrxiv",
            Self::Osti => "osti",
            Self::Zenodo => "zenodo",
            Self::Elsevier => "elsevier",
            Self::Wiley => "wiley",
            Self::Springer => "springer",
            Self::PublisherDirect => "publisher_direct",
            Self::Institution => "institution",
            Self::InstitutionWebVpn => "institution_webvpn",
            Self::Browser => "browser",
            Self::Obscura => "obscura",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "snake_case")]
pub enum Version {
    #[default]
    Unknown,
    Published,
    Accepted,
    Preprint,
}

impl Version {
    pub fn rank(self) -> u8 {
        match self {
            Self::Published => 0,
            Self::Accepted => 1,
            Self::Preprint => 2,
            Self::Unknown => 3,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    #[default]
    Pdf,
    JatsXml,
    Html,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "snake_case")]
pub enum RouteCost {
    #[default]
    Free,
    Metered,
    RequiresAuth,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct Candidate {
    pub provider: ProviderId,
    pub url: String,
    #[serde(default)]
    pub version: Option<Version>,
    #[serde(default)]
    pub format: Format,
    #[serde(default)]
    pub priority: u8,
    #[serde(default)]
    pub route_cost: RouteCost,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum OutcomeStatus {
    #[default]
    Unsupported,
    FoundLocal,
    FetchedOa,
    FetchedTdm,
    FetchedInstitution,
    FetchedBrowser,
    /// Requires user authentication/SSO (solvable via one-shot manual unlock).
    NeedsLogin,
    /// Explicitly requires a one-shot manual action (SSO/MFA/WebVPN/legal challenge).
    ManualRequired,
    /// User did not complete the one-shot manual action before the timeout elapsed.
    ManualTimeout,
    /// Legal human verification / JS challenge solvable via one-shot manual browser action.
    Challenge,
    /// Confirmed lack of institutional subscription/entitlement — terminal, never trigger manual login.
    NotEntitled,
    /// DOI / identifier confirmed nonexistent in metadata/handle registry — terminal, no retries.
    NotFound,
    NoOaVersion,
    BlockedByHost,
    RateLimited,
    VerifyRejected,
    Timeout,
    NetworkError,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeCategory {
    Success,
    NotEntitled,
    SolvableManual,
    TransientNetwork,
    TerminalOther,
}

impl OutcomeStatus {
    pub fn is_success(self) -> bool {
        matches!(
            self,
            Self::FoundLocal
                | Self::FetchedOa
                | Self::FetchedTdm
                | Self::FetchedInstitution
                | Self::FetchedBrowser
        )
    }

    /// True ONLY when the institution/account genuinely lacks subscription entitlement.
    /// Terminal: must NEVER trigger manual login or retry loops.
    pub fn is_not_entitled(self) -> bool {
        matches!(self, Self::NotEntitled)
    }

    /// True when a one-shot user action in a real browser can legally unlock access.
    pub fn is_manual_solvable(self) -> bool {
        matches!(
            self,
            Self::NeedsLogin | Self::ManualRequired | Self::Challenge
        )
    }

    /// True for transient transport/rate-limit errors (distinct from entitlement & login).
    pub fn is_transient_network(self) -> bool {
        matches!(self, Self::NetworkError | Self::Timeout | Self::RateLimited)
    }

    pub fn category(self) -> OutcomeCategory {
        if self.is_success() {
            OutcomeCategory::Success
        } else if self.is_not_entitled() {
            OutcomeCategory::NotEntitled
        } else if self.is_manual_solvable() {
            OutcomeCategory::SolvableManual
        } else if self.is_transient_network() {
            OutcomeCategory::TransientNetwork
        } else {
            OutcomeCategory::TerminalOther
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unsupported => "UNSUPPORTED",
            Self::FoundLocal => "FOUND_LOCAL",
            Self::FetchedOa => "FETCHED_OA",
            Self::FetchedTdm => "FETCHED_TDM",
            Self::FetchedInstitution => "FETCHED_INSTITUTION",
            Self::FetchedBrowser => "FETCHED_BROWSER",
            Self::NeedsLogin => "NEEDS_LOGIN",
            Self::ManualRequired => "MANUAL_REQUIRED",
            Self::ManualTimeout => "MANUAL_TIMEOUT",
            Self::Challenge => "CHALLENGE",
            Self::NotEntitled => "NOT_ENTITLED",
            Self::NotFound => "NOT_FOUND",
            Self::NoOaVersion => "NO_OA_VERSION",
            Self::BlockedByHost => "BLOCKED_BY_HOST",
            Self::RateLimited => "RATE_LIMITED",
            Self::VerifyRejected => "VERIFY_REJECTED",
            Self::Timeout => "TIMEOUT",
            Self::NetworkError => "NETWORK_ERROR",
        }
    }
}

/// Honest accounting of where a task's latency came from. Never conflate warm cache with cold network.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "snake_case")]
pub enum CacheTier {
    /// Fresh network fetch from a cold process/unpooled path.
    #[default]
    ColdNetwork,
    /// Network fetch executed through the long-lived daemon (warm HTTP pool/ledger/session).
    WarmDaemon,
    /// Served directly from daemon/router in-memory recent-result cache.
    WarmCache,
    /// Existing verified local artifact on disk / Zotero reused without network download.
    LocalReuse,
}

impl CacheTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ColdNetwork => "cold_network",
            Self::WarmDaemon => "warm_daemon",
            Self::WarmCache => "warm_cache",
            Self::LocalReuse => "local_reuse",
        }
    }
}

/// Per-request fetch options for interactive one-shot manual unlock and cache-tier attribution.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct FetchOptions {
    /// When true and a solvable manual condition occurs (never for NOT_ENTITLED),
    /// launch/reuse a single visible browser window for one-shot unlock and auto-continue.
    #[serde(default)]
    pub interactive_manual: bool,
    /// Baseline cache tier hint (e.g. ColdNetwork for CLI, WarmDaemon for daemon).
    #[serde(default)]
    pub cache_tier_hint: CacheTier,
    /// Optional override timeout in seconds for one-shot manual unlock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_timeout_secs: Option<u64>,
    /// Optional per-request browser override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_browser: Option<bool>,
    /// Optional per-request institutional access override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_institution: Option<bool>,
    /// Batch executor sets this so manual unlock actions are scheduled in the
    /// background instead of blocking a download worker slot.
    #[serde(default)]
    pub defer_manual_unlock: bool,
}

/// Actionable descriptor for a one-shot manual unlock (SSO/MFA/WebVPN/legal challenge).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct PendingManualAction {
    pub action_id: String,
    #[serde(default)]
    pub paper_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doi: Option<String>,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher: Option<String>,
    /// e.g. "browser", "webvpn", "publisher_sso"
    pub channel: String,
    /// Reuse scope for session persistence (e.g. "publisher:elsevier", "webvpn:zju").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// e.g. "institutional_sso", "webvpn_expired", "legal_challenge", "js_redirect"
    pub reason: String,
    /// True iff a single user action can legally resolve this. Must be false for NOT_ENTITLED.
    pub solvable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(default)]
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// "pending", "in_progress", "resolved", "timeout", "dismissed"
    #[serde(default)]
    pub state: String,
}

pub type ManualActionHint = PendingManualAction;

/// Request payload for triggering a one-shot manual unlock from CLI, Daemon JSONL, or HUD UI.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct ManualUnlockRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paper: Option<PaperRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub school_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

/// Per-task telemetry reported in CLI output, JSONL, daemon snapshots, and HUD.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct TaskTelemetry {
    #[serde(default)]
    pub latency_ms: u64,
    #[serde(default)]
    pub cache_tier: CacheTier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_used: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher: Option<String>,
    #[serde(default)]
    pub browser_opens: u32,
    #[serde(default)]
    pub manual_interventions: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unexpected_events: Vec<String>,
    #[serde(default)]
    pub coalesced: bool,
}

/// Health of one authentication/session scope (never contains secrets/passwords/raw cookie values).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct SessionHealthEntry {
    pub scope: String,
    pub label: String,
    /// "campus", "webvpn", or "publisher"
    pub kind: String,
    /// "valid", "present", "expired", "missing", "unreachable", "unknown"
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid: Option<bool>,
    #[serde(default)]
    pub cookie_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Aggregated personal session vault, campus/WebVPN, and browser health report.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct SessionStatusReport {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub campus_direct_ok: Option<bool>,
    #[serde(default)]
    pub webvpn_kind: String,
    #[serde(default)]
    pub webvpn_base: String,
    #[serde(default)]
    pub webvpn_ticket_present: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webvpn_valid: Option<bool>,
    #[serde(default)]
    pub webvpn_expired: bool,
    #[serde(default)]
    pub webvpn_state: String,
    #[serde(default)]
    pub entries: Vec<SessionHealthEntry>,
    #[serde(default)]
    pub browser_active_sessions: u32,
    #[serde(default)]
    pub browser_total_launches: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum AttemptStatus {
    Success,
    HttpError,
    Blocked,
    RateLimited,
    Rejected,
    Timeout,
    NetworkError,
    Cancelled,
    Skipped,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Attempt {
    pub provider: ProviderId,
    pub url: String,
    pub status: AttemptStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct Verification {
    pub ok: bool,
    pub reason: String,
    pub pages: usize,
    #[serde(default)]
    pub title_match: Option<bool>,
    #[serde(default)]
    pub has_text: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Artifact {
    pub path: PathBuf,
    pub sha256: String,
    pub bytes: u64,
    pub format: Format,
    #[serde(default)]
    pub version: Option<Version>,
    pub source: ProviderId,
    #[serde(default)]
    pub verification: Verification,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct PaperResult {
    pub schema: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pmid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pmcid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arxiv_id: Option<String>,
    pub status: OutcomeStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<Artifact>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ProviderId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attempts: Vec<Attempt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zotero_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zotero_collection: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zotero_status: Option<String>,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default)]
    pub telemetry: TaskTelemetry,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_action: Option<PendingManualAction>,
    /// User-facing fallback guide for manual acquisition (where to open, what to
    /// expect, and one-click unlock command when available).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_download: Option<ManualDownloadGuide>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format_info: Option<FormatAdaptationInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_failures: Vec<SourceFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_hint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct ManualDownloadGuide {
    /// Machine-readable reason: not_subscribed, login_required, challenge, host_blocked, network, manual_required, etc.
    pub reason_kind: String,
    /// Short human-readable explanation of why automatic download stopped.
    pub summary: String,
    /// Primary page the user should open in a browser (omitted when no concrete URL exists).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub open_url: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alternate_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<String>,
    #[serde(default)]
    pub requires_institution_login: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub one_click_command: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct FormatAdaptationInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_format: Option<Format>,
    /// "native_publisher_pdf", "synthesized_from_jats_xml", or "synthesized_from_html"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pdf_origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synthesized_pdf_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_json_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fulltext_md_path: Option<PathBuf>,
    #[serde(default)]
    pub paperforge_ready: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub si_paths: Vec<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct SourceFailure {
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    pub error_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_action: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct JobSummary {
    pub job_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// "running", "paused", "cancelled", "completed"
    pub state: String,
    pub total: usize,
    #[serde(default)]
    pub counts: std::collections::HashMap<String, usize>,
    #[serde(default)]
    pub completed: usize,
    #[serde(default)]
    pub failed: usize,
    #[serde(default)]
    pub papers_per_sec: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eta_ms: Option<u64>,
    #[serde(default)]
    pub updated_at_ms: u64,
}

impl PaperResult {
    pub fn new(paper: &PaperRef) -> Self {
        Self {
            schema: 1,
            input: paper.input.clone(),
            doi: paper.doi.clone(),
            pmid: paper.pmid.clone(),
            pmcid: paper.pmcid.clone(),
            arxiv_id: paper.arxiv_id.clone(),
            ..Default::default()
        }
    }
}

#[derive(Clone)]
pub struct ProviderContext {
    pub client: reqwest::Client,
    pub config: std::sync::Arc<crate::config::Config>,
    pub limiter: std::sync::Arc<crate::ratelimit::RateLimiters>,
}

/// Shared PDF/XML magic checks used by provider and verifier code.
pub fn looks_like_pdf(bytes: &[u8]) -> bool {
    bytes.starts_with(b"%PDF-")
}

pub fn looks_like_html(bytes: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(2048)]).to_ascii_lowercase();
    head.contains("<html") || head.contains("<!doctype html") || head.contains("just a moment")
}

pub fn challenge_markers(bytes: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(8192)]).to_ascii_lowercase();
    head.contains("just a moment")
        || head.contains("cf-chl")
        || head.contains("challenge-platform")
        || head.contains("captcha")
        || head.contains("access denied")
        || head.contains("verify you are human")
        || head.contains("attention required")
}
