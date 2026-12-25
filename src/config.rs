//! Environment-backed configuration with test-friendly public fields.

use crate::error::{FetchError, Result};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct Config {
    pub output_dir: PathBuf,
    pub data_dir: PathBuf,
    pub openalex_api_key: Option<String>,
    pub unpaywall_email: Option<String>,
    pub elsevier_api_key: Option<String>,
    pub elsevier_insttoken: Option<String>,
    pub wiley_tdm_token: Option<String>,
    pub springer_api_key: Option<String>,
    pub openalex_api_base: String,
    pub unpaywall_base: String,
    pub europepmc_base: String,
    pub ncbi_pmc_base: String,
    pub ncbi_eutils_base: String,
    pub elsevier_base: String,
    pub wiley_base: String,
    pub springer_base: String,
    pub doi_handle_base: String,
    pub max_cost_usd: f64,
    pub automated_deadline: Duration,
    pub route_timeout: Duration,
    pub max_global_concurrency: usize,
    pub max_batch_concurrency: usize,
    pub max_host_concurrency: usize,
    pub host_min_interval: Duration,
    pub max_download_bytes: u64,
    pub zotero_base_url: String,
    pub zotero_auto_attach: bool,
    pub browser_enabled: bool,
    pub browser_headless: bool,
    pub browser_executable: Option<PathBuf>,
    pub browser_timeout: Duration,
    pub browser_idle_timeout: Duration,
    pub institution_enabled: bool,
    pub institution_mode: String,
    pub webvpn_base: String,
    /// `wrd` (Sangfor WRD), `ezproxy`, `carsi`, `shibboleth`, or `custom` template.
    pub webvpn_kind: String,
    pub webvpn_rewrite_key: String,
    pub webvpn_rewrite_iv: Option<String>,
    pub webvpn_login_key: String,
    pub webvpn_url_style: String,
    pub webvpn_template: Option<String>,
    pub webvpn_login_url: Option<String>,
    pub webvpn_probe_url: Option<String>,
    pub webvpn_cookie_name: Option<String>,
    pub webvpn_ticket_file: Option<PathBuf>,
    pub webvpn_profile_dir_override: Option<PathBuf>,
    pub webvpn_timeout: Duration,
    /// Optional identifier for the active school profile in the session vault.
    pub school_id: Option<String>,
    /// Human-readable display name for the active school profile.
    pub school_name: Option<String>,
    /// Allow one-shot interactive manual unlock when automated routes need user login/challenge.
    pub manual_unlock_enabled: bool,
    /// Explicit timeout waiting for the user to complete a one-shot manual unlock.
    pub manual_unlock_timeout: Duration,
    /// Optional path override for the personal persistent session & cookie vault.
    pub session_vault_file: Option<PathBuf>,
    /// Optional local loopback bind address for the embedded floating HUD HTTP/SSE server.
    pub ui_listen: Option<String>,
    /// Customizable output filename template (e.g. `{first_author}_{year}_{short_title}_{doi}`).
    pub filename_template: Option<String>,
    /// Auto-synthesize searchable PDF for JATS XML / HTML fulltext so PaperForge pipelines work seamlessly.
    pub ensure_pdf: bool,
    /// CARSI IdP / entityID or organization domain for WAYFless institutional SSO.
    pub carsi_idp: Option<String>,
    /// Shibboleth / OpenAthens WAYF / IdP URL.
    pub shibboleth_wayf: Option<String>,
    /// Optional explicit SOCKS5 / HTTP proxy URL (e.g. user's campus connector). Never rotates proxies.
    pub network_proxy: Option<String>,
    /// Explicit opt-in to accept self-signed certificates on private campus gateways.
    pub accept_invalid_certs: bool,
    /// Race direct publisher PDF URLs for known publishers alongside OA APIs.
    /// Disable in offline/mock harnesses so they never touch real publisher hosts.
    pub publisher_direct_enabled: bool,
}

impl Default for Config {
    fn default() -> Self {
        let home = std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .unwrap_or_else(|_| ".".to_string());
        Self {
            output_dir: PathBuf::from("out"),
            data_dir: PathBuf::from(home).join(".paperforge-fetch"),
            openalex_api_key: None,
            unpaywall_email: None,
            elsevier_api_key: None,
            elsevier_insttoken: None,
            wiley_tdm_token: None,
            springer_api_key: None,
            openalex_api_base: "https://api.openalex.org".to_string(),
            unpaywall_base: "https://api.unpaywall.org".to_string(),
            europepmc_base: "https://www.ebi.ac.uk/europepmc/webservices/rest".to_string(),
            ncbi_pmc_base: "https://pmc.ncbi.nlm.nih.gov/tools/idconv/api/v1/articles".to_string(),
            ncbi_eutils_base: "https://eutils.ncbi.nlm.nih.gov/entrez/eutils".to_string(),
            elsevier_base: "https://api.elsevier.com/content/article/doi".to_string(),
            wiley_base: "https://api.wiley.com/onlinelibrary/tdm/v1/articles".to_string(),
            springer_base: "https://api.springernature.com".to_string(),
            doi_handle_base: "https://doi.org/api/handles".to_string(),
            max_cost_usd: 1.0,
            automated_deadline: Duration::from_secs(30),
            route_timeout: Duration::from_secs(15),
            max_global_concurrency: 16,
            max_batch_concurrency: 8,
            max_host_concurrency: 2,
            host_min_interval: Duration::from_millis(150),
            max_download_bytes: 200 * 1024 * 1024,
            zotero_base_url: "http://localhost:23119/api".to_string(),
            zotero_auto_attach: false,
            browser_enabled: false,
            browser_headless: true,
            browser_executable: None,
            browser_timeout: Duration::from_secs(45),
            browser_idle_timeout: Duration::from_secs(30),
            institution_enabled: false,
            institution_mode: "auto".to_string(),
            webvpn_base: String::new(),
            webvpn_kind: "wrd".to_string(),
            webvpn_rewrite_key: "wrdvpnisthebest!".to_string(),
            webvpn_rewrite_iv: None,
            webvpn_login_key: "wrdvpnisawesome!".to_string(),
            webvpn_url_style: "plain".to_string(),
            webvpn_template: None,
            webvpn_login_url: None,
            webvpn_probe_url: None,
            webvpn_cookie_name: None,
            webvpn_ticket_file: None,
            webvpn_profile_dir_override: None,
            webvpn_timeout: Duration::from_secs(20),
            school_id: None,
            school_name: None,
            manual_unlock_enabled: false,
            manual_unlock_timeout: Duration::from_secs(180),
            session_vault_file: None,
            ui_listen: None,
            filename_template: None,
            ensure_pdf: false,
            carsi_idp: None,
            shibboleth_wayf: None,
            network_proxy: None,
            accept_invalid_certs: false,
            publisher_direct_enabled: true,
        }
    }
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let mut cfg = Self::default();

        if let Ok(v) = std::env::var("PAPERFORGE_FETCH_OUTPUT_DIR") {
            if !v.trim().is_empty() {
                cfg.output_dir = PathBuf::from(v);
            }
        }
        if let Ok(v) = std::env::var("PAPERFORGE_FETCH_DATA_DIR") {
            if !v.trim().is_empty() {
                cfg.data_dir = PathBuf::from(v);
            }
        }
        cfg.openalex_api_key = env_nonempty("OPENALEX_API_KEY");
        cfg.unpaywall_email = env_nonempty("UNPAYWALL_EMAIL")
            .or_else(|| env_nonempty("PAPERFORGE_FETCH_EMAIL"))
            .or_else(|| env_nonempty("PAPERFORGE_FETCH_CONTACT"));
        cfg.elsevier_api_key =
            env_nonempty("ELSEVIER_API_KEY").or_else(|| env_nonempty("ELSEVIER_TDM_KEY"));
        cfg.elsevier_insttoken = env_nonempty("ELSEVIER_INSTTOKEN");
        cfg.wiley_tdm_token = env_nonempty("WILEY_TDM_TOKEN");
        cfg.springer_api_key = env_nonempty("SPRINGER_API_KEY");
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_ELSEVIER_BASE") {
            cfg.elsevier_base = v.trim_end_matches('/').to_string();
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_WILEY_BASE") {
            cfg.wiley_base = v.trim_end_matches('/').to_string();
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_SPRINGER_BASE") {
            cfg.springer_base = v.trim_end_matches('/').to_string();
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_DOI_HANDLE_BASE") {
            cfg.doi_handle_base = v.trim_end_matches('/').to_string();
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_OPENALEX_API_BASE") {
            cfg.openalex_api_base = v.trim_end_matches('/').to_string();
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_UNPAYWALL_BASE") {
            cfg.unpaywall_base = v.trim_end_matches('/').to_string();
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_EUROPEPMC_BASE") {
            cfg.europepmc_base = v.trim_end_matches('/').to_string();
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_NCBI_PMC_BASE") {
            cfg.ncbi_pmc_base = v.trim_end_matches('/').to_string();
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_NCBI_EUTILS_BASE") {
            cfg.ncbi_eutils_base = v.trim_end_matches('/').to_string();
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_MAX_COST_USD") {
            cfg.max_cost_usd = parse_f64("PAPERFORGE_FETCH_MAX_COST_USD", &v)?;
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_DEADLINE_SECS") {
            cfg.automated_deadline =
                Duration::from_secs(parse_u64("PAPERFORGE_FETCH_DEADLINE_SECS", &v)?);
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_ROUTE_TIMEOUT_SECS") {
            cfg.route_timeout =
                Duration::from_secs(parse_u64("PAPERFORGE_FETCH_ROUTE_TIMEOUT_SECS", &v)?);
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_GLOBAL_CONCURRENCY") {
            cfg.max_global_concurrency =
                parse_usize("PAPERFORGE_FETCH_GLOBAL_CONCURRENCY", &v)?.max(1);
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_BATCH_CONCURRENCY") {
            cfg.max_batch_concurrency =
                parse_usize("PAPERFORGE_FETCH_BATCH_CONCURRENCY", &v)?.max(1);
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_HOST_CONCURRENCY") {
            cfg.max_host_concurrency = parse_usize("PAPERFORGE_FETCH_HOST_CONCURRENCY", &v)?.max(1);
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_HOST_INTERVAL_MS") {
            cfg.host_min_interval =
                Duration::from_millis(parse_u64("PAPERFORGE_FETCH_HOST_INTERVAL_MS", &v)?);
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_MAX_DOWNLOAD_MB") {
            cfg.max_download_bytes =
                parse_u64("PAPERFORGE_FETCH_MAX_DOWNLOAD_MB", &v)?.saturating_mul(1024 * 1024);
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_ZOTERO_URL") {
            cfg.zotero_base_url = v.trim_end_matches('/').to_string();
        }
        cfg.zotero_auto_attach = env_bool("PAPERFORGE_FETCH_ZOTERO_AUTO_ATTACH");
        cfg.browser_enabled = env_bool("PAPERFORGE_FETCH_BROWSER_ENABLED");
        if env_nonempty("PAPERFORGE_FETCH_BROWSER_HEADLESS").is_some() {
            cfg.browser_headless = env_bool("PAPERFORGE_FETCH_BROWSER_HEADLESS");
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_BROWSER_EXECUTABLE") {
            cfg.browser_executable = Some(PathBuf::from(v));
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_BROWSER_TIMEOUT_SECS") {
            cfg.browser_timeout =
                Duration::from_secs(parse_u64("PAPERFORGE_FETCH_BROWSER_TIMEOUT_SECS", &v)?);
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_BROWSER_IDLE_SECS") {
            cfg.browser_idle_timeout =
                Duration::from_secs(parse_u64("PAPERFORGE_FETCH_BROWSER_IDLE_SECS", &v)?.max(1));
        }
        cfg.institution_enabled = env_bool("PAPERFORGE_FETCH_INSTITUTION_ENABLED");
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_INSTITUTION_MODE") {
            cfg.institution_mode = v.trim().to_ascii_lowercase();
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_WEBVPN_BASE") {
            cfg.webvpn_base = v.trim_end_matches('/').to_string();
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_WEBVPN_KIND")
            .or_else(|| env_nonempty("PAPERFORGE_FETCH_WEBVPN_TYPE"))
        {
            cfg.webvpn_kind = v.trim().to_ascii_lowercase();
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_WEBVPN_TEMPLATE") {
            cfg.webvpn_template = Some(v);
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_WEBVPN_LOGIN_URL") {
            cfg.webvpn_login_url = Some(v);
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_WEBVPN_PROBE_URL") {
            cfg.webvpn_probe_url = Some(v);
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_WEBVPN_COOKIE_NAME") {
            cfg.webvpn_cookie_name = Some(v);
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_WEBVPN_REWRITE_KEY") {
            cfg.webvpn_rewrite_key = v;
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_WEBVPN_REWRITE_IV") {
            cfg.webvpn_rewrite_iv = Some(v);
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_WEBVPN_LOGIN_KEY") {
            cfg.webvpn_login_key = v;
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_WEBVPN_URL_STYLE") {
            cfg.webvpn_url_style = v.trim().to_ascii_lowercase();
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_WEBVPN_TICKET_FILE") {
            cfg.webvpn_ticket_file = Some(PathBuf::from(v));
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_WEBVPN_PROFILE_DIR") {
            cfg.webvpn_profile_dir_override = Some(PathBuf::from(v));
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_WEBVPN_TIMEOUT_SECS") {
            cfg.webvpn_timeout =
                Duration::from_secs(parse_u64("PAPERFORGE_FETCH_WEBVPN_TIMEOUT_SECS", &v)?);
        }
        cfg.school_id = env_nonempty("PAPERFORGE_FETCH_SCHOOL_ID");
        cfg.school_name = env_nonempty("PAPERFORGE_FETCH_SCHOOL_NAME");
        cfg.manual_unlock_enabled = env_bool("PAPERFORGE_FETCH_MANUAL_UNLOCK");
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_MANUAL_TIMEOUT_SECS") {
            cfg.manual_unlock_timeout =
                Duration::from_secs(parse_u64("PAPERFORGE_FETCH_MANUAL_TIMEOUT_SECS", &v)?.max(5));
        }
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_SESSION_VAULT_FILE") {
            cfg.session_vault_file = Some(PathBuf::from(v));
        }
        cfg.ui_listen = env_nonempty("PAPERFORGE_FETCH_UI_LISTEN");
        cfg.filename_template = env_nonempty("PAPERFORGE_FETCH_FILENAME_TEMPLATE");
        cfg.ensure_pdf = env_bool("PAPERFORGE_FETCH_ENSURE_PDF");
        cfg.carsi_idp = env_nonempty("PAPERFORGE_FETCH_CARSI_IDP");
        cfg.shibboleth_wayf = env_nonempty("PAPERFORGE_FETCH_SHIBBOLETH_WAYF");
        cfg.network_proxy = env_nonempty("PAPERFORGE_FETCH_NETWORK_PROXY");
        cfg.accept_invalid_certs = env_bool("PAPERFORGE_FETCH_ACCEPT_INVALID_CERTS");
        if let Some(v) = env_nonempty("PAPERFORGE_FETCH_PUBLISHER_DIRECT") {
            cfg.publisher_direct_enabled = matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            );
        }

        Ok(cfg)
    }

    pub fn ledger_path(&self) -> PathBuf {
        self.data_dir.join("ledger.sqlite")
    }

    pub fn output_path(&self, paper: &crate::domain::PaperRef) -> PathBuf {
        self.output_dir
            .join(format!("{}.pdf", paper.safe_filename()))
    }

    pub fn temp_dir(&self) -> PathBuf {
        self.output_dir.join(".tmp")
    }

    pub fn browser_profile_dir(&self) -> PathBuf {
        let base = if self.data_dir.is_absolute() {
            self.data_dir.clone()
        } else {
            std::env::current_dir()
                .unwrap_or_default()
                .join(&self.data_dir)
        };
        base.join("browser-profile")
    }

    pub fn webvpn_ticket_path(&self) -> PathBuf {
        self.webvpn_ticket_file
            .clone()
            .unwrap_or_else(|| self.data_dir.join("webvpn-cookies.json"))
    }

    pub fn webvpn_profile_dir(&self) -> PathBuf {
        self.webvpn_profile_dir_override
            .clone()
            .unwrap_or_else(|| self.data_dir.join("webvpn-profile"))
    }

    pub fn session_vault_path(&self) -> PathBuf {
        self.session_vault_file
            .clone()
            .unwrap_or_else(|| self.data_dir.join("session-vault.json"))
    }

    pub fn schools_override_path(&self) -> PathBuf {
        self.data_dir.join("schools.json")
    }

    /// Apply a `SchoolPreset` onto this configuration (never stores passwords).
    pub fn apply_school_preset(&mut self, preset: &crate::institution::SchoolPreset) {
        self.institution_enabled = true;
        self.school_id = Some(preset.id.clone());
        self.school_name = Some(preset.name.clone());
        self.webvpn_base = preset.webvpn_base.trim_end_matches('/').to_string();
        self.webvpn_kind = preset.kind.as_str().to_string();
        self.webvpn_template = preset.template.clone();
        self.carsi_idp = preset.carsi_idp.clone();
        self.webvpn_url_style = preset
            .url_style
            .clone()
            .unwrap_or_else(|| "plain".to_string());
        self.webvpn_rewrite_key = preset
            .rewrite_key
            .clone()
            .unwrap_or_else(|| crate::institution::DEFAULT_REWRITE_KEY.to_string());
        self.webvpn_rewrite_iv = preset.rewrite_iv.clone();
        self.webvpn_login_url = preset.login_url.clone();
    }
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().and_then(|v| {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn env_bool(name: &str) -> bool {
    env_nonempty(name)
        .map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
}

fn parse_u64(name: &str, value: &str) -> Result<u64> {
    value.parse::<u64>().map_err(|_| {
        FetchError::Config(format!("{name} must be an unsigned integer, got {value:?}"))
    })
}

fn parse_usize(name: &str, value: &str) -> Result<usize> {
    value.parse::<usize>().map_err(|_| {
        FetchError::Config(format!("{name} must be an unsigned integer, got {value:?}"))
    })
}

fn parse_f64(name: &str, value: &str) -> Result<f64> {
    let parsed = value
        .parse::<f64>()
        .map_err(|_| FetchError::Config(format!("{name} must be a number, got {value:?}")))?;
    if !parsed.is_finite() || parsed < 0.0 {
        return Err(FetchError::Config(format!(
            "{name} must be a finite non-negative number"
        )));
    }
    Ok(parsed)
}
