//! Core error type shared by all PaperForge-fetch modules.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum FetchError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("url error: {0}")]
    Url(#[from] url::ParseError),
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("provider error: {0}")]
    Provider(String),
    #[error("host {host} blocked for {secs}s: {reason}")]
    HostBlocked {
        host: String,
        secs: u64,
        reason: String,
    },
    #[error("rate limited: {0}")]
    RateLimited(String),
    #[error("verification failed: {0}")]
    Verification(String),
    #[error("config error: {0}")]
    Config(String),
    #[error("zotero error: {0}")]
    Zotero(String),
    #[error("not entitled ({}): {reason}", publisher.as_deref().unwrap_or("unknown"))]
    NotEntitled {
        publisher: Option<String>,
        reason: String,
    },
    #[error("manual action required ({action_id}): {reason}")]
    ManualRequired { action_id: String, reason: String },
    #[error("manual action timed out ({action_id}) after {elapsed_secs}s")]
    ManualTimeout {
        action_id: String,
        elapsed_secs: u64,
    },
    #[error("browser error: {0}")]
    Browser(String),
    #[error("auth error: {0}")]
    Auth(String),
    #[error("auth_expired: {0}")]
    AuthExpired(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("network error: {0}")]
    Network(String),
    #[error("timeout: {0}")]
    Timeout(String),
}

impl FetchError {
    pub fn is_not_entitled(&self) -> bool {
        matches!(self, Self::NotEntitled { .. })
    }

    pub fn is_manual_solvable(&self) -> bool {
        matches!(self, Self::ManualRequired { .. })
    }

    pub fn is_auth_expired(&self) -> bool {
        matches!(self, Self::AuthExpired(_))
    }

    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::NotFound(_))
    }

    pub fn is_transient_network(&self) -> bool {
        matches!(
            self,
            Self::Network(_) | Self::Timeout(_) | Self::RateLimited(_) | Self::Http(_)
        )
    }
}

pub type Result<T, E = FetchError> = std::result::Result<T, E>;
