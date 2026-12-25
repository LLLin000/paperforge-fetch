//! Institutional publisher access via campus direct or multi-school WebVPN.
//!
//! Supports:
//! - `wrd`: Sangfor WRD/Wengine WebVPN (`webvpn.zju.edu.cn` and generic WRD
//!   universities). URL targets are encoded as `hex(iv) + hex(AES-128-CFB(hostname))`;
//!   the classic WRD target-host key is `wrdvpnisthebest!` with `plain` URL style.
//!   `vpn.zju.edu.cn` is a separate aTrust portal and is never treated as a
//!   URL-rewriting WRD WebVPN or mixed with WRD cookies.
//! - `ezproxy`: EZproxy `login?url=` or configurable template.
//! - `custom`: Generic template with `{base}`, `{url}`, `{url_encoded}`, `{host}`.
//!
//! Compliance & session persistence:
//! - NEVER stores user passwords; only gateway cookies/tickets are stored in the
//!   personal `SessionVault` (atomic write, restricted permissions, redacted logs).
//! - Campus direct (`ProviderId::Institution`) and WebVPN (`ProviderId::InstitutionWebVpn`)
//!   are modeled independently so a single publisher blocking a WebVPN exit IP
//!   (e.g., Springer CDN HTTP 406) falls back cleanly to campus direct without
//!   poisoning the WebVPN gateway for other publishers.

use crate::config::Config;
use crate::domain::{
    Candidate, Format, PaperRef, ProviderId, RouteCost, SessionHealthEntry, SessionStatusReport,
    Version,
};
use crate::error::{FetchError, Result};
pub use crate::session_vault::SavedCookie;
use crate::session_vault::{
    read_secret_file_bytes, write_secret_file_atomic, SessionVault,
    TICKET_PREFIX as VAULT_TICKET_PREFIX,
};
use aes::cipher::{generic_array::GenericArray, BlockEncrypt, KeyInit};
use aes::Aes128;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

pub const DEFAULT_WEBVPN_BASE: &str = "";
pub const DEFAULT_REWRITE_KEY: &str = "wrdvpnisthebest!";
pub const DEFAULT_LOGIN_KEY: &str = "wrdvpnisawesome!";
pub const TICKET_PREFIX: &str = VAULT_TICKET_PREFIX;
const PUBLISHER_WEBVPN_BLOCK_TTL: Duration = Duration::from_secs(1800);
const EMBEDDED_SCHOOLS_JSON: &str = include_str!("../data/schools.json");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstitutionMode {
    Auto,
    Direct,
    WebVpn,
}

impl InstitutionMode {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "direct" | "campus" | "campus_direct" => Self::Direct,
            "webvpn" | "web_vpn" | "vpn" => Self::WebVpn,
            _ => Self::Auto,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Direct => "direct",
            Self::WebVpn => "webvpn",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebVpnUrlStyle {
    /// `...?vpn-12-o2-<host>` (used by newer ZJU WebVPN clients).
    Query,
    /// `...` without the extra `vpn-12-o2` query parameter (default, widely compatible).
    Plain,
}

impl WebVpnUrlStyle {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "query" | "vpn_query" => Self::Query,
            _ => Self::Plain,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebVpnKind {
    /// Sangfor WRD/Wengine WebVPN (ZJU and many Chinese universities).
    Wrd,
    /// EZproxy `login?url=` or `{host_dashed}` host-rewrite deployments.
    #[serde(rename = "ezproxy", alias = "ez_proxy")]
    EzProxy,
    /// CARSI / Shibboleth SAML WAYFless institutional federation.
    Carsi,
    /// OpenAthens / generic Shibboleth WAYF institutional SSO.
    #[serde(alias = "openathens")]
    Shibboleth,
    /// Generic prefix/query template with `{base}`, `{url}`, `{url_encoded}`, `{host}`, `{host_dashed}`.
    Custom,
}

impl WebVpnKind {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ezproxy" | "ez_proxy" | "ez" => Self::EzProxy,
            "carsi" => Self::Carsi,
            "shibboleth" | "openathens" | "idp" | "wayf" => Self::Shibboleth,
            "custom" | "template" | "prefix" | "query" => Self::Custom,
            _ => Self::Wrd,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Wrd => "wrd",
            Self::EzProxy => "ezproxy",
            Self::Carsi => "carsi",
            Self::Shibboleth => "shibboleth",
            Self::Custom => "custom",
        }
    }
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Curated school gateway preset (zero passwords stored).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SchoolPreset {
    pub id: String,
    pub name: String,
    pub kind: WebVpnKind,
    pub webvpn_base: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carsi_idp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url_style: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chinese_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub province: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rewrite_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rewrite_iv: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_url: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub verified: bool,
}

static BUILTIN_SCHOOLS: OnceLock<Vec<SchoolPreset>> = OnceLock::new();

/// Return the embedded built-in multi-school preset catalog (`data/schools.json`).
pub fn builtin_school_presets() -> &'static [SchoolPreset] {
    BUILTIN_SCHOOLS.get_or_init(|| {
        serde_json::from_str::<Vec<SchoolPreset>>(EMBEDDED_SCHOOLS_JSON)
            .expect("embedded data/schools.json must be valid JSON")
    })
}

/// Parse a user override `schools.json` file (accepts either a JSON array or `{"schools": [...]}`).
fn load_user_school_overrides(data_dir: &Path) -> Vec<SchoolPreset> {
    let path = data_dir.join("schools.json");
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    if raw.trim().is_empty() {
        return Vec::new();
    }
    if let Ok(list) = serde_json::from_str::<Vec<SchoolPreset>>(&raw) {
        return list;
    }
    #[derive(Deserialize)]
    struct Wrapped {
        schools: Vec<SchoolPreset>,
    }
    match serde_json::from_str::<Wrapped>(&raw) {
        Ok(wrapped) => wrapped.schools,
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "ignoring malformed user schools.json override"
            );
            Vec::new()
        }
    }
}

/// Load built-in presets merged with optional user overrides from `<data_dir>/schools.json`.
///
/// User entries with the same case-insensitive `id` replace the built-in entry;
/// new user entries are appended.
pub fn load_school_presets(data_dir: Option<&Path>) -> Vec<SchoolPreset> {
    let mut merged = builtin_school_presets().to_vec();
    let Some(dir) = data_dir else {
        return merged;
    };
    let overrides = load_user_school_overrides(dir);
    for custom in overrides {
        let custom_id = custom.id.trim().to_ascii_lowercase();
        if custom_id.is_empty() {
            continue;
        }
        if let Some(existing) = merged
            .iter_mut()
            .find(|p| p.id.trim().to_ascii_lowercase() == custom_id)
        {
            *existing = custom;
        } else {
            merged.push(custom);
        }
    }
    merged
}

fn kind_rank(kind: WebVpnKind) -> u8 {
    match kind {
        WebVpnKind::Wrd => 0,
        WebVpnKind::Carsi => 1,
        WebVpnKind::EzProxy => 2,
        WebVpnKind::Shibboleth => 3,
        WebVpnKind::Custom => 4,
    }
}

fn preset_matches_token(p: &SchoolPreset, token: &str) -> bool {
    if p.id.to_lowercase().contains(token)
        || p.name.to_lowercase().contains(token)
        || p.webvpn_base.to_lowercase().contains(token)
        || p.kind.as_str().contains(token)
    {
        return true;
    }
    if p.chinese_name
        .as_deref()
        .is_some_and(|cn| cn.to_lowercase().contains(token))
    {
        return true;
    }
    if p.aliases.iter().any(|a| a.to_lowercase().contains(token)) {
        return true;
    }
    if p.carsi_idp
        .as_deref()
        .is_some_and(|v| v.to_lowercase().contains(token))
    {
        return true;
    }
    if p.template
        .as_deref()
        .is_some_and(|v| v.to_lowercase().contains(token))
    {
        return true;
    }
    if p.country
        .as_deref()
        .is_some_and(|v| v.to_lowercase().contains(token))
    {
        return true;
    }
    if p.province
        .as_deref()
        .is_some_and(|v| v.to_lowercase().contains(token))
    {
        return true;
    }
    false
}

fn score_school_preset(p: &SchoolPreset, q: &str) -> Option<u8> {
    let id_l = p.id.to_lowercase();
    if id_l == q {
        return Some(0);
    }
    if p.chinese_name
        .as_deref()
        .is_some_and(|cn| cn.to_lowercase() == q)
        || p.aliases.iter().any(|a| a.to_lowercase() == q)
    {
        return Some(1);
    }
    if id_l.starts_with(&format!("{q}-")) {
        return Some(2);
    }
    if p.kind.as_str() == q
        || p.country.as_deref().is_some_and(|c| c.to_lowercase() == q)
        || p.province
            .as_deref()
            .is_some_and(|prov| prov.to_lowercase() == q)
    {
        return Some(3);
    }
    if p.name.to_lowercase().starts_with(q)
        || p.chinese_name
            .as_deref()
            .is_some_and(|cn| cn.to_lowercase().starts_with(q))
        || p.aliases.iter().any(|a| a.to_lowercase().starts_with(q))
        || id_l.starts_with(q)
    {
        return Some(4);
    }
    if preset_matches_token(p, q) {
        return Some(5);
    }
    let tokens: Vec<&str> = q.split_whitespace().filter(|t| !t.is_empty()).collect();
    if tokens.len() > 1 && tokens.iter().all(|tok| preset_matches_token(p, tok)) {
        return Some(6);
    }
    None
}

/// Return built-in multi-school presets and filter by optional bilingual search query.
pub fn search_school_presets(query: Option<&str>) -> Vec<SchoolPreset> {
    search_school_presets_with_dir(query, None)
}

/// Return built-in multi-school presets merged with optional `<data_dir>/schools.json`
/// overrides, filtered and ranked by an optional bilingual query (Chinese name,
/// pinyin/abbr alias, English name, domain, country/province, or gateway kind).
pub fn search_school_presets_with_dir(
    query: Option<&str>,
    data_dir: Option<&Path>,
) -> Vec<SchoolPreset> {
    let presets = load_school_presets(data_dir);
    let Some(q) = query
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
    else {
        return presets;
    };
    let mut scored: Vec<(u8, bool, u8, usize, SchoolPreset)> = presets
        .into_iter()
        .enumerate()
        .filter_map(|(idx, p)| {
            let score = score_school_preset(&p, &q)?;
            let unverified_rank = !p.verified;
            let k_rank = kind_rank(p.kind);
            Some((score, unverified_rank, k_rank, idx, p))
        })
        .collect();
    scored.sort_by_key(|(score, unverified, k_rank, idx, _)| (*score, *unverified, *k_rank, *idx));
    scored.into_iter().map(|(_, _, _, _, p)| p).collect()
}

/// Build a CARSI / Shibboleth WAYFless institutional SSO initiation URL for
/// major publishers (when `carsi_idp` or `shibboleth_wayf` is configured).
pub fn carsi_wayfless_url(real_url: &str, idp_entity: &str) -> Result<String> {
    let parsed = url::Url::parse(real_url)?;
    let host = parsed
        .host_str()
        .ok_or_else(|| FetchError::Config("URL has no host".into()))?
        .to_ascii_lowercase();
    let target_encoded =
        url::form_urlencoded::byte_serialize(real_url.as_bytes()).collect::<String>();
    let idp_encoded =
        url::form_urlencoded::byte_serialize(idp_entity.as_bytes()).collect::<String>();

    let initiation = if host.contains("sciencedirect.com") || host.contains("elsevier.com") {
        format!(
            "https://www.sciencedirect.com/user/institution/login?targetURL={target_encoded}&entityID={idp_encoded}"
        )
    } else if host.contains("springer.com") || host.contains("nature.com") {
        format!("https://wayf.springernature.com/?redirect_uri={target_encoded}&idp={idp_encoded}")
    } else if host.contains("wiley.com") {
        format!(
            "https://onlinelibrary.wiley.com/action/ssostart?idp={idp_encoded}&redirectUri={target_encoded}"
        )
    } else if host.contains("ieee.org") {
        format!(
            "https://ieeexplore.ieee.org/servlet/wayf.jsp?entityId={idp_encoded}&url={target_encoded}"
        )
    } else if host.contains("tandfonline.com") {
        format!(
            "https://www.tandfonline.com/action/ssostart?idp={idp_encoded}&redirectUri={target_encoded}"
        )
    } else if host.contains("cnki.net") {
        format!("https://fsso.cnki.net/?returnurl={target_encoded}")
    } else if host.contains("wanfangdata.com.cn") {
        format!("https://login.wanfangdata.com.cn/carsi?return={target_encoded}")
    } else if host.contains("cqvip.com") {
        format!("https://carsi.cqvip.com/?returnurl={target_encoded}")
    } else {
        // Generic Shibboleth DS/WAYF initiation
        real_url.to_string()
    };
    Ok(initiation)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WebVpnProbe {
    pub webvpn_base: String,
    pub mode: String,
    pub ticket_present: bool,
    pub reachable: bool,
    pub session_valid: bool,
    pub status: Option<u16>,
    pub final_url: Option<String>,
    pub message: Option<String>,
}

/// Classification of a gateway HTTP response so callers never mistake a
/// transient network/5xx error or upstream publisher 406 for an expired ticket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatewayResponseClass {
    Valid,
    SessionExpired,
    PublisherBlockedOnWebVpn,
    TransientError,
}

pub fn classify_gateway_response(
    status: u16,
    final_url: &str,
    body_prefix: &[u8],
) -> GatewayResponseClass {
    let lower_url = final_url.to_ascii_lowercase();
    if status == 406 {
        return GatewayResponseClass::PublisherBlockedOnWebVpn;
    }
    if status >= 500 || status == 429 || status == 408 {
        return GatewayResponseClass::TransientError;
    }
    if lower_url.contains("/login")
        || lower_url.contains("/cas/login")
        || lower_url.contains("wengine-vpn")
        || looks_like_login_page(body_prefix)
    {
        return GatewayResponseClass::SessionExpired;
    }
    if status < 400 {
        GatewayResponseClass::Valid
    } else {
        GatewayResponseClass::TransientError
    }
}

#[derive(Clone, Default)]
struct AuthState {
    ticket: Option<String>,
    ticket_cookie: String,
    route: Option<String>,
    cookies: Vec<SavedCookie>,
    session_valid: Option<bool>,
    generation: u64,
}

impl std::fmt::Debug for AuthState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthState")
            .field("ticket_present", &self.ticket.is_some())
            .field("ticket_cookie", &self.ticket_cookie)
            .field("route_present", &self.route.is_some())
            .field("cookie_count", &self.cookies.len())
            .field("session_valid", &self.session_valid)
            .field("generation", &self.generation)
            .finish()
    }
}

#[derive(Clone)]
pub struct InstitutionClient {
    config: Arc<Config>,
    school_id: String,
    school_name: String,
    requested_mode: InstitutionMode,
    webvpn_base: String,
    webvpn_host: String,
    kind: WebVpnKind,
    rewrite_key: String,
    rewrite_iv: Option<String>,
    url_style: WebVpnUrlStyle,
    template: Option<String>,
    login_url: Option<String>,
    probe_url: Option<String>,
    cookie_name_override: Option<String>,
    http: reqwest::Client,
    jar: Arc<reqwest::cookie::Jar>,
    vault: Arc<SessionVault>,
    auth: Arc<std::sync::Mutex<AuthState>>,
    events: Option<Arc<crate::events::EventBus>>,
    last_event: Arc<std::sync::Mutex<Option<String>>>,
    ticket_file: PathBuf,
    file_stamp: Arc<std::sync::Mutex<Option<FileStamp>>>,
    /// Per-publisher WebVPN blocks (e.g., Springer CDN returning 406 to WebVPN exit IP).
    /// Scoped strictly to publisher host — never poisons the WebVPN gateway globally.
    publisher_webvpn_blocks: Arc<std::sync::Mutex<HashMap<String, (Instant, String)>>>,
    /// Single-flight lock so concurrent tasks needing on-demand WebVPN login open
    /// at most ONE interactive login browser.
    login_lock: Arc<tokio::sync::Mutex<()>>,
    /// True only once a direct campus-network fetch has succeeded in this process.
    campus_direct_verified: Arc<std::sync::atomic::AtomicBool>,
}

impl InstitutionClient {
    pub fn new(config: &Config) -> Result<Self> {
        Self::new_with_events(config, None)
    }

    pub fn new_with_events(
        config: &Config,
        events: Option<Arc<crate::events::EventBus>>,
    ) -> Result<Self> {
        let vault = Arc::new(SessionVault::open(config.session_vault_path())?);
        Self::new_with_vault(config, events, vault)
    }

    pub fn new_with_vault(
        config: &Config,
        events: Option<Arc<crate::events::EventBus>>,
        vault: Arc<SessionVault>,
    ) -> Result<Self> {
        let config = Arc::new(config.clone());
        let webvpn_base = config.webvpn_base.trim().trim_end_matches('/').to_string();
        let (base_url, webvpn_host) = if webvpn_base.is_empty() {
            (None, String::new())
        } else {
            let parsed = url::Url::parse(&webvpn_base)
                .map_err(|e| FetchError::Config(format!("invalid WebVPN base URL: {e}")))?;
            let host = parsed
                .host_str()
                .ok_or_else(|| FetchError::Config("WebVPN base URL has no host".into()))?
                .to_ascii_lowercase();
            (Some(parsed), host)
        };
        let kind = WebVpnKind::parse(&config.webvpn_kind);
        if kind == WebVpnKind::Wrd && webvpn_host == "vpn.zju.edu.cn" {
            return Err(FetchError::Config(
                "vpn.zju.edu.cn is the aTrust client portal, not the WRD URL-rewriting WebVPN; configure https://webvpn.zju.edu.cn instead".into(),
            ));
        }
        let requested_mode = InstitutionMode::parse(&config.institution_mode);
        let school_id = config
            .school_id
            .clone()
            .unwrap_or_else(|| default_school_id(&webvpn_host));
        let school_name = config
            .school_name
            .clone()
            .unwrap_or_else(|| default_school_name(&webvpn_host));
        let rewrite_key = config.webvpn_rewrite_key.clone();
        let rewrite_iv = config.webvpn_rewrite_iv.clone();
        let url_style = WebVpnUrlStyle::parse(&config.webvpn_url_style);
        let template = config.webvpn_template.clone();
        let login_url = config.webvpn_login_url.clone();
        let probe_url = config.webvpn_probe_url.clone();
        let cookie_name_override = config.webvpn_cookie_name.clone();
        let ticket_file = config.webvpn_ticket_path();
        let jar = Arc::new(reqwest::cookie::Jar::default());
        let initial = load_auth_state(
            &config,
            &school_id,
            &webvpn_host,
            kind,
            cookie_name_override.as_deref(),
            &vault,
            &jar,
            base_url.as_ref(),
        );
        vault.populate_cookie_jar(&jar);
        let http = build_institution_http(&config, &jar)?;
        let stamp = file_stamp(&ticket_file);
        Ok(Self {
            config,
            school_id,
            school_name,
            requested_mode,
            webvpn_base,
            webvpn_host,
            kind,
            rewrite_key,
            rewrite_iv,
            url_style,
            template,
            login_url,
            probe_url,
            cookie_name_override,
            http,
            jar,
            vault,
            auth: Arc::new(std::sync::Mutex::new(initial)),
            events,
            last_event: Arc::new(std::sync::Mutex::new(None)),
            ticket_file,
            file_stamp: Arc::new(std::sync::Mutex::new(stamp)),
            publisher_webvpn_blocks: Arc::new(std::sync::Mutex::new(HashMap::new())),
            login_lock: Arc::new(tokio::sync::Mutex::new(())),
            campus_direct_verified: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        })
    }

    pub fn enabled(&self) -> bool {
        self.config.institution_enabled
    }

    pub fn session_vault(&self) -> &Arc<SessionVault> {
        &self.vault
    }

    pub fn school_id(&self) -> &str {
        &self.school_id
    }

    pub fn school_name(&self) -> &str {
        &self.school_name
    }

    pub fn webvpn_host(&self) -> &str {
        &self.webvpn_host
    }

    fn auth_snapshot(&self) -> AuthState {
        self.auth.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn has_credentials(&self, state: &AuthState) -> bool {
        match self.kind {
            WebVpnKind::Wrd => state
                .ticket
                .as_deref()
                .is_some_and(|v| !v.trim().is_empty()),
            WebVpnKind::EzProxy | WebVpnKind::Custom => !state.cookies.is_empty(),
            WebVpnKind::Carsi | WebVpnKind::Shibboleth => {
                !state.cookies.is_empty()
                    || self.config.carsi_idp.is_some()
                    || self.config.shibboleth_wayf.is_some()
            }
        }
    }

    pub fn is_webvpn_configured(&self) -> bool {
        !self.webvpn_base.is_empty()
    }

    fn is_gateway_configured(&self) -> bool {
        self.is_webvpn_configured()
            || (matches!(self.kind, WebVpnKind::Carsi | WebVpnKind::Shibboleth)
                && (self.config.carsi_idp.is_some() || self.config.shibboleth_wayf.is_some()))
    }

    pub fn effective_mode(&self) -> InstitutionMode {
        let state = self.auth_snapshot();
        match self.requested_mode {
            InstitutionMode::Auto => {
                if self.is_gateway_configured()
                    && self.has_credentials(&state)
                    && state.session_valid != Some(false)
                {
                    InstitutionMode::WebVpn
                } else {
                    InstitutionMode::Direct
                }
            }
            other => other,
        }
    }

    pub fn requested_mode(&self) -> InstitutionMode {
        self.requested_mode
    }

    pub fn webvpn_base(&self) -> &str {
        &self.webvpn_base
    }

    pub fn webvpn_kind(&self) -> WebVpnKind {
        self.kind
    }

    pub fn ticket_present(&self) -> bool {
        let state = self.auth_snapshot();
        self.has_credentials(&state)
    }

    pub fn is_webvpn(&self) -> bool {
        self.effective_mode() == InstitutionMode::WebVpn
    }

    pub fn webvpn_ready(&self) -> bool {
        let state = self.auth_snapshot();
        self.requested_mode != InstitutionMode::Direct
            && self.is_gateway_configured()
            && self.has_credentials(&state)
            && state.session_valid != Some(false)
    }

    pub fn needs_login(&self) -> bool {
        if self.requested_mode == InstitutionMode::Direct {
            return false;
        }
        let state = self.auth_snapshot();
        match self.requested_mode {
            InstitutionMode::WebVpn => {
                !self.has_credentials(&state) || state.session_valid == Some(false)
            }
            InstitutionMode::Auto => {
                // In Auto mode, campus direct still works; WebVPN only "needs login"
                // when WebVPN credentials were configured but expired.
                self.has_credentials(&state) && state.session_valid == Some(false)
            }
            InstitutionMode::Direct => false,
        }
    }

    pub fn session_valid(&self) -> Option<bool> {
        self.auth_snapshot().session_valid
    }

    pub fn mark_campus_direct_verified(&self) {
        self.campus_direct_verified
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn campus_direct_verified(&self) -> bool {
        self.campus_direct_verified
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn login_key(&self) -> &str {
        &self.config.webvpn_login_key
    }

    pub fn rewrite_key(&self) -> &str {
        &self.rewrite_key
    }

    /// Record that a specific upstream publisher host blocked the WebVPN exit
    /// IP (e.g., Springer CDN HTTP 406). Does NOT mark the WebVPN session
    /// expired and does NOT affect other publishers or campus-direct routes.
    pub fn mark_publisher_webvpn_blocked(&self, host: &str, reason: &str) {
        let key = normalize_host(host);
        if key.is_empty() || key == self.webvpn_host {
            return;
        }
        let mut blocks = self
            .publisher_webvpn_blocks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        blocks.insert(key, (Instant::now(), reason.to_string()));
    }

    pub fn is_publisher_webvpn_blocked(&self, host: &str) -> bool {
        let key = normalize_host(host);
        if key.is_empty() {
            return false;
        }
        let mut blocks = self
            .publisher_webvpn_blocks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        blocks.retain(|_, (at, _)| at.elapsed() < PUBLISHER_WEBVPN_BLOCK_TTL);
        blocks.contains_key(&key)
    }

    pub fn clear_publisher_webvpn_blocks(&self) {
        self.publisher_webvpn_blocks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Return the cookie-jar-backed HTTP client synced with both WebVPN
    /// gateway cookies and persisted publisher cookies from `SessionVault`.
    pub fn http_for_downloads(&self) -> reqwest::Client {
        self.sync_auth_if_changed();
        if self.vault.sync_if_changed() {
            self.vault.populate_cookie_jar(&self.jar);
        }
        self.http.clone()
    }

    /// Refresh the shared HTTP cookie jar from the personal `SessionVault`
    /// (called after a one-shot browser manual unlock persists new cookies).
    pub fn sync_vault_into_jar(&self) {
        self.vault.populate_cookie_jar(&self.jar);
    }

    pub fn cookie_header(&self) -> Option<String> {
        self.sync_auth_if_changed();
        let state = self.auth_snapshot();
        match self.kind {
            WebVpnKind::Wrd => {
                let ticket = state.ticket.as_deref()?.trim();
                if ticket.is_empty() {
                    return None;
                }
                let mut header = format!("{}={}", state.ticket_cookie, ticket);
                if let Some(route) = state.route.as_deref().filter(|v| !v.trim().is_empty()) {
                    header.push_str(&format!("; route={route}"));
                }
                Some(header)
            }
            WebVpnKind::EzProxy
            | WebVpnKind::Custom
            | WebVpnKind::Carsi
            | WebVpnKind::Shibboleth => {
                if state.cookies.is_empty() {
                    None
                } else {
                    Some(
                        state
                            .cookies
                            .iter()
                            .filter(|c| !c.name.trim().is_empty())
                            .map(|c| format!("{}={}", c.name, c.value))
                            .collect::<Vec<_>>()
                            .join("; "),
                    )
                }
            }
        }
    }

    pub fn rewrite_url(&self, real_url: &str) -> Result<String> {
        match self.kind {
            WebVpnKind::Wrd => {
                if self.webvpn_base.is_empty() {
                    return Err(FetchError::Config(
                        "WebVPN base URL is not configured; run `paperforge-fetch init --school <query>` or set PAPERFORGE_FETCH_WEBVPN_BASE".into(),
                    ));
                }
                let iv = self
                    .rewrite_iv
                    .as_deref()
                    .unwrap_or(self.rewrite_key.as_str());
                rewrite_url_with_iv(
                    real_url,
                    &self.webvpn_base,
                    &self.rewrite_key,
                    iv,
                    self.url_style,
                )
            }
            WebVpnKind::EzProxy | WebVpnKind::Custom => {
                if self.webvpn_base.is_empty() {
                    return Err(FetchError::Config(
                        "WebVPN base URL is not configured; run `paperforge-fetch init --school <query>` or set PAPERFORGE_FETCH_WEBVPN_BASE".into(),
                    ));
                }
                let template =
                    self.template
                        .as_deref()
                        .unwrap_or(if self.kind == WebVpnKind::EzProxy {
                            "{base}/login?url={url_encoded}"
                        } else {
                            "{base}/https/{url}"
                        });
                apply_url_template(template, &self.webvpn_base, real_url)
            }
            WebVpnKind::Carsi | WebVpnKind::Shibboleth => {
                if let Some(template) = self.template.as_deref() {
                    apply_url_template(template, &self.webvpn_base, real_url)
                } else {
                    let idp = self
                        .config
                        .carsi_idp
                        .as_deref()
                        .or(self.config.shibboleth_wayf.as_deref())
                        .or_else(|| (!self.webvpn_base.is_empty()).then_some(self.webvpn_base.as_str()))
                        .ok_or_else(|| {
                            FetchError::Config(
                                "CARSI/Shibboleth IdP is not configured; run `paperforge-fetch init --school <query>` or set PAPERFORGE_FETCH_CARSI_IDP".into(),
                            )
                        })?;
                    carsi_wayfless_url(real_url, idp)
                }
            }
        }
    }

    /// Rewrite a target URL for WebVPN when WebVPN is active/requested.
    pub fn prepare_url(&self, real_url: &str) -> Result<String> {
        self.sync_auth_if_changed();
        if self.requested_mode == InstitutionMode::Direct {
            return Ok(real_url.to_string());
        }
        if !self.webvpn_ready() {
            return Err(FetchError::AuthExpired(
                "institutional WebVPN session is missing or expired; complete one-shot WebVPN login".into(),
            ));
        }
        let host = url::Url::parse(real_url)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()));
        if host.as_deref() == Some(self.webvpn_host.as_str()) {
            return Ok(real_url.to_string());
        }
        self.rewrite_url(real_url)
    }

    /// Reload credentials from `SessionVault`, ticket file, and environment
    /// without restarting the daemon.
    pub async fn reload_auth(&self) -> Result<bool> {
        let _ = self.vault.reload();
        let base_url = if self.webvpn_base.is_empty() {
            None
        } else {
            Some(
                url::Url::parse(&self.webvpn_base)
                    .map_err(|e| FetchError::Config(format!("invalid WebVPN base URL: {e}")))?,
            )
        };
        let state = load_auth_state(
            &self.config,
            &self.school_id,
            &self.webvpn_host,
            self.kind,
            self.cookie_name_override.as_deref(),
            &self.vault,
            &self.jar,
            base_url.as_ref(),
        );
        self.vault.populate_cookie_jar(&self.jar);
        let present = self.has_credentials(&state);
        {
            let mut auth = self.auth.lock().unwrap_or_else(|e| e.into_inner());
            auth.ticket = state.ticket;
            auth.ticket_cookie = state.ticket_cookie;
            auth.route = state.route;
            auth.cookies = state.cookies;
            auth.session_valid = if present { Some(true) } else { Some(false) };
            auth.generation = auth.generation.wrapping_add(1);
        }
        *self.file_stamp.lock().unwrap_or_else(|e| e.into_inner()) = file_stamp(&self.ticket_file);
        *self.last_event.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.clear_publisher_webvpn_blocks();
        self.publish_webvpn(
            if present { "reloaded" } else { "missing" },
            present,
            if present { Some(true) } else { Some(false) },
            Some(if present {
                "institutional credentials reloaded"
            } else {
                "no institutional credentials found"
            }),
        );
        Ok(present)
    }

    pub fn sync_auth_if_changed(&self) -> bool {
        let vault_changed = self.vault.sync_if_changed();
        let current = file_stamp(&self.ticket_file);
        let previous = *self.file_stamp.lock().unwrap_or_else(|e| e.into_inner());
        if !vault_changed && current == previous {
            return false;
        }
        let base_url = if self.webvpn_base.is_empty() {
            None
        } else {
            match url::Url::parse(&self.webvpn_base) {
                Ok(u) => Some(u),
                Err(_) => return false,
            }
        };
        let state = load_auth_state(
            &self.config,
            &self.school_id,
            &self.webvpn_host,
            self.kind,
            self.cookie_name_override.as_deref(),
            &self.vault,
            &self.jar,
            base_url.as_ref(),
        );
        self.vault.populate_cookie_jar(&self.jar);
        let present = self.has_credentials(&state);
        let was_valid = self.session_valid();
        {
            let mut auth = self.auth.lock().unwrap_or_else(|e| e.into_inner());
            auth.ticket = state.ticket;
            auth.ticket_cookie = state.ticket_cookie;
            auth.route = state.route;
            auth.cookies = state.cookies;
            auth.session_valid = if present { None } else { Some(false) };
            auth.generation = auth.generation.wrapping_add(1);
        }
        *self.file_stamp.lock().unwrap_or_else(|e| e.into_inner()) = current;
        if was_valid == Some(false) && present {
            self.last_event
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
        }
        self.publish_webvpn(
            if present { "loaded" } else { "missing" },
            present,
            if present { None } else { Some(false) },
            Some("institutional credential file changed"),
        );
        true
    }

    fn publish_webvpn(
        &self,
        state: &str,
        ticket_present: bool,
        session_valid: Option<bool>,
        message: Option<&str>,
    ) {
        let key = format!(
            "{state}|{ticket_present}|{session_valid:?}|{}",
            message.unwrap_or("")
        );
        let mut last = self.last_event.lock().unwrap_or_else(|e| e.into_inner());
        if last.as_deref() == Some(key.as_str()) {
            return;
        }
        *last = Some(key);
        if let Some(events) = &self.events {
            events.webvpn_status(state, ticket_present, session_valid, message);
            events.auth_state(SessionHealthEntry {
                scope: format!("webvpn:{}", self.school_id),
                label: self.school_name.clone(),
                kind: "webvpn".to_string(),
                state: state.to_string(),
                valid: session_valid,
                cookie_count: self.auth_snapshot().cookies.len(),
                base_url: (!self.webvpn_base.is_empty()).then(|| self.webvpn_base.clone()),
                updated_at_ms: Some(crate::events::now_ms()),
                message: message.map(ToString::to_string),
            });
            if let Ok(summary_val) = serde_json::to_value(self.vault.summary()) {
                events.session_vault_status(summary_val);
            }
        }
    }

    /// Build a secret-free `SessionStatusReport` combining campus direct,
    /// WebVPN, personal session vault entries, and browser lifecycle metrics.
    pub fn session_status_report(
        &self,
        browser_active_sessions: u32,
        browser_total_launches: u64,
    ) -> SessionStatusReport {
        self.sync_auth_if_changed();
        let summary = self.vault.summary();
        let ticket_present = self.ticket_present();
        let valid = self.session_valid();
        let webvpn_expired = ticket_present && valid == Some(false);
        let webvpn_state = if self.requested_mode == InstitutionMode::Direct {
            "direct_only"
        } else if !self.is_gateway_configured() && !ticket_present {
            "unconfigured"
        } else if !ticket_present {
            "missing"
        } else if valid == Some(false) {
            "expired"
        } else if valid == Some(true) {
            "valid"
        } else {
            "present"
        };

        let campus_verified = self.campus_direct_verified();
        // Never claim verified campus_direct_ok=true when campus access has not
        // been verified — especially when mode=auto and WebVPN is expired.
        let campus_direct_ok = if !self.enabled() {
            None
        } else if self.requested_mode == InstitutionMode::WebVpn {
            Some(false)
        } else if campus_verified {
            Some(true)
        } else if webvpn_expired {
            Some(false)
        } else {
            None
        };
        let campus_state = if !self.enabled() {
            "disabled"
        } else if self.requested_mode == InstitutionMode::WebVpn {
            "webvpn_only"
        } else if campus_verified {
            "verified"
        } else {
            "unverified"
        };
        let campus_msg = if webvpn_expired && !campus_verified {
            format!(
                "mode={}; WebVPN session expired and campus direct access is unverified",
                self.requested_mode.as_str()
            )
        } else {
            format!("mode={}", self.requested_mode.as_str())
        };

        let mut entries: Vec<SessionHealthEntry> = Vec::new();
        entries.push(SessionHealthEntry {
            scope: "campus:direct".to_string(),
            label: "Campus Direct Network".to_string(),
            kind: "campus".to_string(),
            state: campus_state.to_string(),
            valid: campus_direct_ok,
            cookie_count: 0,
            base_url: None,
            updated_at_ms: Some(crate::events::now_ms()),
            message: Some(campus_msg),
        });
        entries.push(SessionHealthEntry {
            scope: format!("webvpn:{}", self.school_id),
            label: self.school_name.clone(),
            kind: "webvpn".to_string(),
            state: webvpn_state.to_string(),
            valid,
            cookie_count: self.auth_snapshot().cookies.len(),
            base_url: (!self.webvpn_base.is_empty()).then(|| self.webvpn_base.clone()),
            updated_at_ms: Some(crate::events::now_ms()),
            message: webvpn_expired.then(|| "WebVPN ticket expired; re-login required".to_string()),
        });
        for school in &summary.schools {
            let scope = format!("webvpn:{}", school.school_id);
            if entries.iter().any(|e| e.scope == scope) {
                continue;
            }
            entries.push(SessionHealthEntry {
                scope,
                label: school.display_name.clone(),
                kind: "webvpn".to_string(),
                state: school.state.clone(),
                valid: school.session_valid,
                cookie_count: school.cookie_count,
                base_url: Some(school.base_url.clone()),
                updated_at_ms: Some(school.updated_at_ms),
                message: school.last_message.clone(),
            });
        }
        for pub_entry in &summary.publishers {
            entries.push(SessionHealthEntry {
                scope: format!("publisher:{}", pub_entry.publisher),
                label: pub_entry.display_name.clone(),
                kind: "publisher".to_string(),
                state: pub_entry.state.clone(),
                valid: pub_entry.session_valid,
                cookie_count: pub_entry.cookie_count,
                base_url: pub_entry.domains.first().map(|d| format!("https://{d}")),
                updated_at_ms: Some(pub_entry.updated_at_ms),
                message: pub_entry.last_message.clone(),
            });
        }

        let report_msg = webvpn_expired.then(|| {
            "WebVPN session is expired; re-authenticate via `paperforge-fetch webvpn-login` or verify campus network access"
                .to_string()
        });

        SessionStatusReport {
            campus_direct_ok,
            webvpn_kind: self.kind.as_str().to_string(),
            webvpn_base: self.webvpn_base.clone(),
            webvpn_ticket_present: ticket_present,
            webvpn_valid: valid,
            webvpn_expired,
            webvpn_state: webvpn_state.to_string(),
            entries,
            browser_active_sessions,
            browser_total_launches,
            vault_path: Some(summary.vault_path),
            message: report_msg,
        }
    }

    pub fn mark_session_valid(&self, message: &str) {
        let cookies = {
            let mut auth = self.auth.lock().unwrap_or_else(|e| e.into_inner());
            if auth.session_valid == Some(true) {
                return;
            }
            auth.session_valid = Some(true);
            auth.cookies.clone()
        };
        if !cookies.is_empty() && !self.webvpn_host.is_empty() {
            let _ = self.vault.upsert_school_cookies(
                &self.school_id,
                &self.school_name,
                self.kind.as_str(),
                &self.webvpn_base,
                &self.webvpn_host,
                cookies,
                Some(true),
                Some(message),
            );
        } else {
            let _ = self
                .vault
                .mark_school_status(&self.school_id, Some(true), Some(message));
        }
        let present = self.ticket_present();
        self.publish_webvpn("valid", present, Some(true), Some(message));
    }

    pub fn mark_session_expired(&self, doi: Option<&str>, message: &str) -> bool {
        let (newly_expired, cookies) = {
            let mut auth = self.auth.lock().unwrap_or_else(|e| e.into_inner());
            if auth.session_valid == Some(false) {
                (false, Vec::new())
            } else {
                auth.session_valid = Some(false);
                (true, auth.cookies.clone())
            }
        };
        if !newly_expired {
            return false;
        }
        if !cookies.is_empty() && !self.webvpn_host.is_empty() {
            let _ = self.vault.upsert_school_cookies(
                &self.school_id,
                &self.school_name,
                self.kind.as_str(),
                &self.webvpn_base,
                &self.webvpn_host,
                cookies,
                Some(false),
                Some(message),
            );
        } else {
            let _ = self
                .vault
                .mark_school_status(&self.school_id, Some(false), Some(message));
        }
        let present = self.ticket_present();
        self.publish_webvpn("expired", present, Some(false), Some(message));
        if let Some(events) = &self.events {
            events.login_required("webvpn", Some(self.webvpn_base.as_str()), doi, message);
        }
        true
    }

    pub fn login_url(&self) -> String {
        self.login_url.clone().unwrap_or_else(|| {
            if self.webvpn_base.is_empty() {
                String::new()
            } else {
                format!("{}/login", self.webvpn_base.trim_end_matches('/'))
            }
        })
    }

    pub fn probe_url(&self) -> String {
        self.probe_url.clone().unwrap_or_else(|| {
            if self.webvpn_base.is_empty() {
                String::new()
            } else {
                format!("{}/", self.webvpn_base.trim_end_matches('/'))
            }
        })
    }

    /// On-demand, single-flight one-shot WebVPN login integrated directly into
    /// the fetch/daemon flow. Opens AT MOST ONE visible login browser window,
    /// saves cookies to both `SessionVault` and the legacy cookie file, closes
    /// the full browser process tree, and immediately reloads this client's
    /// cookie jar so the caller can continue downloading without restarting.
    pub async fn login_webvpn_once(&self, timeout: Duration) -> Result<PathBuf> {
        let _guard = self.login_lock.lock().await;
        // Re-check after acquiring lock: another concurrent task may have just logged in!
        self.sync_auth_if_changed();
        if self.webvpn_ready() && self.session_valid() == Some(true) {
            return Ok(self.ticket_file.clone());
        }

        #[cfg(feature = "browser")]
        {
            let path = interactive_webvpn_login_with_vault(
                &self.config,
                Some(&self.vault),
                timeout,
                self.config.browser_executable.as_deref(),
                false,
            )
            .await?;
            let _ = self.reload_auth().await?;
            Ok(path)
        }
        #[cfg(not(feature = "browser"))]
        {
            let _ = timeout;
            Err(FetchError::Config(
                "on-demand WebVPN login requires building with `--features browser`".into(),
            ))
        }
    }

    pub async fn probe(&self) -> WebVpnProbe {
        self.sync_auth_if_changed();
        let base = self.webvpn_base.clone();
        let mode = self.effective_mode().as_str();
        if self.requested_mode == InstitutionMode::Direct {
            return WebVpnProbe {
                webvpn_base: base,
                mode: mode.to_string(),
                ticket_present: self.ticket_present(),
                reachable: true,
                session_valid: true,
                status: None,
                final_url: None,
                message: Some("direct campus mode (WebVPN not active)".to_string()),
            };
        }
        if !self.is_gateway_configured() {
            return WebVpnProbe {
                webvpn_base: base,
                mode: mode.to_string(),
                ticket_present: self.ticket_present(),
                reachable: false,
                session_valid: false,
                status: None,
                final_url: None,
                message: Some(
                    "WebVPN is not configured; run `paperforge-fetch init --school <query>` or set PAPERFORGE_FETCH_WEBVPN_BASE"
                        .to_string(),
                ),
            };
        }
        if !self.ticket_present() {
            if self.requested_mode == InstitutionMode::WebVpn {
                self.mark_session_expired(
                    None,
                    "WebVPN ticket missing; complete one-shot WebVPN login",
                );
            }
            return WebVpnProbe {
                webvpn_base: base,
                mode: mode.to_string(),
                ticket_present: false,
                reachable: true,
                session_valid: false,
                status: None,
                final_url: None,
                message: Some(
                    "WebVPN ticket missing; run `paperforge-fetch webvpn-login` or use HUD unlock"
                        .to_string(),
                ),
            };
        }
        let target = self.probe_url();
        let client = self.http.clone();
        let req = client.get(&target).timeout(self.config.webvpn_timeout);
        match req.send().await {
            Ok(resp) => {
                let status = resp.status().as_u16();
                let final_url = resp.url().as_str().to_string();
                let body = resp.text().await.unwrap_or_default();
                let class = classify_gateway_response(status, &final_url, body.as_bytes());
                let valid = class == GatewayResponseClass::Valid;
                match class {
                    GatewayResponseClass::Valid => {
                        self.mark_session_valid("WebVPN/institutional session accepted");
                    }
                    GatewayResponseClass::SessionExpired => {
                        self.mark_session_expired(
                            None,
                            "institutional gateway redirected to login or session expired",
                        );
                    }
                    GatewayResponseClass::TransientError
                    | GatewayResponseClass::PublisherBlockedOnWebVpn => {
                        // Do NOT poison/expire the ticket on transient gateway 5xx/429 errors.
                    }
                }
                WebVpnProbe {
                    webvpn_base: base,
                    mode: mode.to_string(),
                    ticket_present: self.ticket_present(),
                    reachable: true,
                    session_valid: valid,
                    status: Some(status),
                    final_url: Some(final_url),
                    message: Some(match class {
                        GatewayResponseClass::Valid => "WebVPN session accepted".to_string(),
                        GatewayResponseClass::SessionExpired => {
                            "WebVPN gateway redirected to its login page (ticket expired)"
                                .to_string()
                        }
                        GatewayResponseClass::PublisherBlockedOnWebVpn => {
                            "upstream publisher rejected WebVPN egress IP (HTTP 406)".to_string()
                        }
                        GatewayResponseClass::TransientError => {
                            format!("institutional gateway returned transient HTTP {status}")
                        }
                    }),
                }
            }
            Err(error) => {
                // Transient network/TLS/DNS error is NEVER proof that the ticket expired.
                WebVpnProbe {
                    webvpn_base: base,
                    mode: mode.to_string(),
                    ticket_present: self.ticket_present(),
                    reachable: false,
                    session_valid: false,
                    status: None,
                    final_url: None,
                    message: Some(error.without_url().to_string()),
                }
            }
        }
    }

    /// Build institutional candidates for a DOI across independent campus-direct
    /// (`ProviderId::Institution`) and WebVPN (`ProviderId::InstitutionWebVpn`)
    /// routes.
    ///
    /// In `Auto` mode:
    /// - Campus-direct candidates are ALWAYS emitted even when WebVPN is
    ///   missing, expired, or blocked by a specific publisher's CDN (e.g.,
    ///   Springer HTTP 406).
    /// - WebVPN candidates are emitted alongside campus direct whenever WebVPN
    ///   is ready AND not blocked for this publisher host.
    pub async fn candidates(
        &self,
        paper: &PaperRef,
        http: &reqwest::Client,
    ) -> Result<Vec<Candidate>> {
        self.sync_auth_if_changed();
        if !self.enabled() {
            return Ok(Vec::new());
        }
        let Some(doi) = paper.doi.as_deref().filter(|d| !d.trim().is_empty()) else {
            return Ok(Vec::new());
        };
        if self.requested_mode == InstitutionMode::WebVpn && !self.webvpn_ready() {
            return Err(FetchError::AuthExpired(
                "WebVPN login required: complete one-shot WebVPN login or run `paperforge-fetch webvpn-login`".into(),
            ));
        }

        let target = match resolve_doi_target(doi, http, &self.config).await {
            DoiTargetResolution::Found(url) => url,
            DoiTargetResolution::NotFound => {
                return Err(FetchError::NotFound(format!(
                    "DOI {doi} not found in doi.org handle registry"
                )));
            }
            DoiTargetResolution::Unknown(fallback) => fallback,
        };
        let lower_doi = doi.to_ascii_lowercase();
        let host = url::Url::parse(&target)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
            .unwrap_or_default();

        let mut raw: Vec<(String, Format, u8)> = Vec::new();
        raw.push((target.clone(), Format::Pdf, 78));
        if lower_doi.starts_with("10.1007/")
            || lower_doi.starts_with("10.1186/")
            || host.contains("link.springer.com")
        {
            raw.push((
                format!("https://link.springer.com/content/pdf/{doi}.pdf"),
                Format::Pdf,
                62,
            ));
        }
        if lower_doi.starts_with("10.1002/")
            || lower_doi.starts_with("10.1111/")
            || host.contains("onlinelibrary.wiley.com")
        {
            raw.push((
                format!("https://onlinelibrary.wiley.com/doi/pdf/{doi}"),
                Format::Pdf,
                64,
            ));
            raw.push((
                format!("https://onlinelibrary.wiley.com/doi/pdfdirect/{doi}"),
                Format::Pdf,
                65,
            ));
        }
        if lower_doi.starts_with("10.1080/") || host.contains("tandfonline.com") {
            raw.push((
                format!("https://www.tandfonline.com/doi/pdf/{doi}?needAccess=true"),
                Format::Pdf,
                64,
            ));
        }

        let mut candidates = Vec::new();
        let include_direct = matches!(
            self.requested_mode,
            InstitutionMode::Auto | InstitutionMode::Direct
        );
        let include_webvpn = matches!(
            self.requested_mode,
            InstitutionMode::Auto | InstitutionMode::WebVpn
        ) && self.webvpn_ready();

        for (url, format, priority) in raw {
            let url_host = url::Url::parse(&url)
                .ok()
                .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
                .unwrap_or_else(|| host.clone());
            if include_direct {
                push_unique(
                    &mut candidates,
                    ProviderId::Institution,
                    &url,
                    format,
                    priority,
                );
            }
            if include_webvpn && !self.is_publisher_webvpn_blocked(&url_host) {
                if let Ok(wrapped) = self.rewrite_url(&url) {
                    push_unique(
                        &mut candidates,
                        ProviderId::InstitutionWebVpn,
                        &wrapped,
                        format,
                        // Slightly prefer direct on campus when both exist, while still racing WebVPN
                        priority.saturating_add(1),
                    );
                }
            }
        }
        candidates.sort_by_key(|c| (c.priority, c.format == Format::Html));
        Ok(candidates)
    }
}

fn default_school_id(host: &str) -> String {
    let lower = host.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return "unconfigured".to_string();
    }
    if let Some(preset) = builtin_school_presets().iter().find(|p| {
        url::Url::parse(&p.webvpn_base)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
            .as_deref()
            == Some(lower.as_str())
    }) {
        return preset.id.clone();
    }
    lower
}

fn default_school_name(host: &str) -> String {
    let lower = host.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return "Unconfigured Institution".to_string();
    }
    if let Some(preset) = builtin_school_presets().iter().find(|p| {
        url::Url::parse(&p.webvpn_base)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
            .as_deref()
            == Some(lower.as_str())
    }) {
        return preset.name.clone();
    }
    lower
}

fn normalize_host(raw: &str) -> String {
    raw.trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    mtime_ns: u128,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let metadata = std::fs::metadata(path).ok()?;
    let mtime_ns = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some(FileStamp {
        len: metadata.len(),
        mtime_ns,
    })
}

fn build_institution_http(
    config: &Config,
    jar: &Arc<reqwest::cookie::Jar>,
) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .user_agent(format!("paperforge-fetch/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::limited(10))
        .cookie_provider(jar.clone());
    if let Some(proxy_url) = config.network_proxy.as_deref() {
        let proxy = reqwest::Proxy::all(proxy_url)
            .map_err(|e| FetchError::Config(format!("invalid network_proxy {proxy_url}: {e}")))?;
        builder = builder.proxy(proxy);
    }
    if config.accept_invalid_certs {
        builder = builder.danger_accept_invalid_certs(true);
    }
    builder.build().map_err(FetchError::Http)
}

fn parse_saved_cookies(raw: &str, fallback_ticket_name: &str) -> Vec<SavedCookie> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
            if let Some(array) = value.as_array() {
                return serde_json::from_value(serde_json::Value::Array(array.clone()))
                    .unwrap_or_default();
            }
            if let Some(array) = value.get("cookies").and_then(serde_json::Value::as_array) {
                let cookies: Vec<SavedCookie> =
                    serde_json::from_value(serde_json::Value::Array(array.clone()))
                        .unwrap_or_default();
                if !cookies.is_empty() {
                    return cookies;
                }
            }
            if let Some(ticket) = value.get("ticket").and_then(serde_json::Value::as_str) {
                let mut cookies = vec![SavedCookie::simple(
                    fallback_ticket_name,
                    ticket,
                    None,
                    Some("/".to_string()),
                )];
                if let Some(route) = value.get("route").and_then(serde_json::Value::as_str) {
                    cookies.push(SavedCookie::simple(
                        "route",
                        route,
                        None,
                        Some("/".to_string()),
                    ));
                }
                return cookies;
            }
        }
    }
    if !trimmed.contains('=') {
        return vec![SavedCookie::simple(
            fallback_ticket_name,
            trimmed,
            None,
            Some("/".to_string()),
        )];
    }
    trimmed
        .split(';')
        .filter_map(|part| {
            let (name, value) = part.trim().split_once('=')?;
            if name.trim().is_empty() {
                return None;
            }
            Some(SavedCookie::simple(
                name.trim(),
                value.trim(),
                None,
                Some("/".to_string()),
            ))
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn load_auth_state(
    config: &Config,
    school_id: &str,
    host: &str,
    kind: WebVpnKind,
    cookie_name_override: Option<&str>,
    vault: &SessionVault,
    jar: &Arc<reqwest::cookie::Jar>,
    base_url: Option<&url::Url>,
) -> AuthState {
    let fallback_ticket_name = cookie_name_override
        .map(ToString::to_string)
        .or_else(|| env_nonempty("PAPERFORGE_FETCH_WEBVPN_COOKIE_NAME"))
        .unwrap_or_else(|| {
            if host.is_empty() {
                format!("{TICKET_PREFIX}default")
            } else {
                format!("{}{}", TICKET_PREFIX, host.replace('.', "_"))
            }
        });

    let mut cookies: Vec<SavedCookie> = Vec::new();
    if let Some(ticket) = env_nonempty("PAPERFORGE_FETCH_WEBVPN_TICKET") {
        let domain = (!host.is_empty()).then(|| host.to_string());
        cookies.push(SavedCookie::simple(
            fallback_ticket_name.clone(),
            ticket,
            domain.clone(),
            Some("/".to_string()),
        ));
        if let Some(route) = env_nonempty("PAPERFORGE_FETCH_WEBVPN_ROUTE") {
            cookies.push(SavedCookie::simple(
                "route",
                route,
                domain,
                Some("/".to_string()),
            ));
        }
    } else if let Ok(bytes) = read_secret_file_bytes(&config.webvpn_ticket_path()) {
        let raw = String::from_utf8_lossy(&bytes);
        cookies = parse_saved_cookies(&raw, &fallback_ticket_name);
    }

    if cookies.is_empty() {
        let from_vault = vault.school_cookies(school_id);
        if !from_vault.is_empty() {
            cookies = from_vault;
        } else if !host.is_empty() {
            cookies = vault.school_cookies(host);
        }
    }

    let ticket = match kind {
        WebVpnKind::Wrd => cookies
            .iter()
            .find(|c| {
                cookie_name_override.is_some_and(|name| c.name == name)
                    || c.name.starts_with(TICKET_PREFIX)
            })
            .map(|c| c.value.clone()),
        _ => None,
    };
    let ticket_cookie = cookies
        .iter()
        .find(|c| {
            cookie_name_override.is_some_and(|name| c.name == name)
                || c.name.starts_with(TICKET_PREFIX)
        })
        .map(|c| c.name.clone())
        .unwrap_or_else(|| fallback_ticket_name.clone());
    let route = cookies
        .iter()
        .find(|c| c.name == "route")
        .map(|c| c.value.clone());

    if let Some(base_url) = base_url {
        let secure = if base_url.scheme() == "https" {
            "; Secure"
        } else {
            ""
        };
        for cookie in &cookies {
            if cookie.name.trim().is_empty() {
                continue;
            }
            let domain = cookie
                .domain
                .as_deref()
                .map(|d| d.trim_start_matches('.'))
                .filter(|d| !d.is_empty())
                .unwrap_or(host);
            let path = cookie.path.as_deref().unwrap_or("/");
            let line = format!(
                "{}={}; Domain={}; Path={}{}",
                cookie.name, cookie.value, domain, path, secure
            );
            jar.add_cookie_str(&line, base_url);
        }
    }

    let inherited_valid = vault
        .school_session_valid_if_matching(school_id, &cookies)
        .or_else(|| {
            (!host.is_empty())
                .then(|| vault.school_session_valid_if_matching(host, &cookies))
                .flatten()
        });

    AuthState {
        ticket,
        ticket_cookie,
        route,
        cookies,
        session_valid: inherited_valid,
        generation: 0,
    }
}

fn apply_url_template(template: &str, base: &str, real_url: &str) -> Result<String> {
    let parsed = url::Url::parse(real_url)?;
    let host = parsed
        .host_str()
        .ok_or_else(|| FetchError::Config("URL has no hostname".into()))?
        .to_ascii_lowercase();
    let host_dashed = host.replace('.', "-");
    let mut path_and_query = parsed.path().to_string();
    if let Some(q) = parsed.query() {
        path_and_query.push('?');
        path_and_query.push_str(q);
    }
    let encoded = url::form_urlencoded::byte_serialize(real_url.as_bytes()).collect::<String>();
    if !template.contains("{url}")
        && !template.contains("{url_encoded}")
        && !template.contains("{host_dashed}")
    {
        return Err(FetchError::Config(
            "WebVPN template must contain {url}, {url_encoded}, or {host_dashed}".into(),
        ));
    }
    Ok(template
        .replace("{base}", base.trim_end_matches('/'))
        .replace("{url_encoded}", &encoded)
        .replace("{url}", real_url)
        .replace("{host_dashed}", &host_dashed)
        .replace("{host}", &host)
        .replace("{path}", &path_and_query))
}

fn push_unique(
    candidates: &mut Vec<Candidate>,
    provider: ProviderId,
    url: &str,
    format: Format,
    priority: u8,
) {
    if candidates
        .iter()
        .any(|c| c.provider == provider && canonical_url_key(&c.url) == canonical_url_key(url))
    {
        return;
    }
    candidates.push(Candidate {
        provider,
        url: url.to_string(),
        version: Some(Version::Published),
        format,
        priority,
        route_cost: RouteCost::RequiresAuth,
    });
}

fn canonical_url_key(raw: &str) -> String {
    raw.trim()
        .trim_end_matches('/')
        .strip_prefix("https://")
        .or_else(|| raw.trim().trim_end_matches('/').strip_prefix("http://"))
        .unwrap_or(raw.trim().trim_end_matches('/'))
        .to_ascii_lowercase()
}

fn translate_publisher_target(raw: &str) -> String {
    if let Ok(parsed) = url::Url::parse(raw) {
        let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
        if host == "linkinghub.elsevier.com" {
            if let Some(pii) = parsed.path_segments().and_then(|mut segments| {
                let first = segments.next()?;
                if first == "retrieve" {
                    let second = segments.next()?;
                    if second == "pii" {
                        return segments.next().map(ToString::to_string);
                    }
                }
                None
            }) {
                return format!("https://www.sciencedirect.com/science/article/pii/{pii}");
            }
        }
    }
    raw.to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DoiTargetResolution {
    Found(String),
    NotFound,
    Unknown(String),
}

/// Resolve a DOI via the configured DOI Handle REST API (`doi_handle_base`).
/// Skips external `doi.org` lookups when the test harness points `openalex_api_base`
/// at loopback without overriding `doi_handle_base`.
pub async fn resolve_doi_target(
    doi: &str,
    http: &reqwest::Client,
    config: &Config,
) -> DoiTargetResolution {
    let fallback = format!("https://doi.org/{doi}");
    let openalex_is_loopback = crate::http::host_from_url(&config.openalex_api_base)
        .is_some_and(|h| crate::http::is_loopback_host(&h));
    let handle_base = config.doi_handle_base.trim_end_matches('/');
    let handle_is_default = handle_base == "https://doi.org/api/handles";
    if handle_base.is_empty() || (openalex_is_loopback && handle_is_default) {
        return DoiTargetResolution::Unknown(fallback);
    }
    let handle_url = format!("{handle_base}/{doi}");
    if let Ok(resp) = http
        .get(handle_url)
        .timeout(Duration::from_secs(4))
        .send()
        .await
    {
        let code = resp.status().as_u16();
        if code == 404 {
            return DoiTargetResolution::NotFound;
        }
        if resp.status().is_success() {
            if let Ok(json) = resp.json::<serde_json::Value>().await {
                if json.get("responseCode").and_then(serde_json::Value::as_i64) == Some(100) {
                    return DoiTargetResolution::NotFound;
                }
                if let Some(values) = json.get("values").and_then(serde_json::Value::as_array) {
                    for value in values {
                        if value.get("type").and_then(serde_json::Value::as_str) == Some("URL") {
                            if let Some(url) = value
                                .get("data")
                                .and_then(|d| d.get("value"))
                                .and_then(serde_json::Value::as_str)
                            {
                                if url.starts_with("http://") || url.starts_with("https://") {
                                    return DoiTargetResolution::Found(translate_publisher_target(
                                        url,
                                    ));
                                }
                            }
                        }
                    }
                }
                if json.get("responseCode").and_then(serde_json::Value::as_i64) == Some(1) {
                    return DoiTargetResolution::Found(fallback);
                }
            }
        }
    }
    DoiTargetResolution::Unknown(fallback)
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().and_then(|v| {
        let t = v.trim();
        (!t.is_empty()).then(|| t.to_string())
    })
}

/// Recognizes an institutional/WebVPN login or entitlement interstitial so the
/// router reports `NEEDS_LOGIN` instead of treating the page as a bad PDF.
pub fn looks_like_login_page(bytes: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(16 * 1024)]).to_ascii_lowercase();
    (head.contains("name=\"_csrf\"")
        && (head.contains("id=\"login\"") || head.contains("wengine-vpn")))
        || (head.contains("access through your institution")
            && (head.contains("sign in") || head.contains("login")))
        || (head.contains("ezproxy") && head.contains("login"))
}

/// Atomically save gateway cookies with restricted permissions.
pub fn save_cookie_file(path: &Path, cookies: &[SavedCookie]) -> Result<()> {
    let json = serde_json::to_vec_pretty(cookies)?;
    write_secret_file_atomic(path, &json)
}

/// Open a real Chrome window at the WebVPN login page and wait via CDP load
/// events (no polling) until the user finishes the interactive SSO/SMS/TOTP
/// flow and the gateway cookie appears. Only gateway cookies are saved; user
/// passwords never enter this process.
#[cfg(feature = "browser")]
pub async fn interactive_webvpn_login(
    config: &Config,
    timeout: Duration,
    executable: Option<&Path>,
    headless: bool,
) -> Result<PathBuf> {
    let vault = SessionVault::open(config.session_vault_path()).ok();
    interactive_webvpn_login_with_vault(config, vault.as_ref(), timeout, executable, headless).await
}

#[cfg(feature = "browser")]
pub async fn interactive_webvpn_login_with_vault(
    config: &Config,
    vault: Option<&SessionVault>,
    timeout: Duration,
    executable: Option<&Path>,
    headless: bool,
) -> Result<PathBuf> {
    use chromiumoxide::cdp::browser_protocol::page::{EventFrameNavigated, EventLoadEventFired};
    use futures_util::StreamExt;

    let base = config.webvpn_base.trim().trim_end_matches('/').to_string();
    if base.is_empty() {
        return Err(FetchError::Config(
            "WebVPN base URL is not configured; run `paperforge-fetch init --school <query>` or set PAPERFORGE_FETCH_WEBVPN_BASE".into(),
        ));
    }
    let webvpn_host = url::Url::parse(&base)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .ok_or_else(|| FetchError::Config("WebVPN base URL has no host".into()))?;
    let kind = WebVpnKind::parse(&config.webvpn_kind);
    if kind == WebVpnKind::Wrd && webvpn_host == "vpn.zju.edu.cn" {
        return Err(FetchError::Config(
            "vpn.zju.edu.cn is aTrust portal, not WRD WebVPN; use https://webvpn.zju.edu.cn".into(),
        ));
    }
    let probe_url = config
        .webvpn_probe_url
        .clone()
        .unwrap_or_else(|| format!("{base}/"));
    let profile_dir = config.webvpn_profile_dir();
    let (mut browser, handler) = crate::browser::launch_browser_session(
        &profile_dir,
        executable,
        headless,
        timeout.max(Duration::from_secs(30)),
    )
    .await?;
    let handler_task = tokio::spawn(async move {
        let mut handler = handler;
        while handler.next().await.is_some() {}
    });
    let login_url = config
        .webvpn_login_url
        .clone()
        .unwrap_or_else(|| format!("{base}/login"));
    let page = match browser.new_page("about:blank").await {
        Ok(p) => p,
        Err(e) => {
            crate::browser::close_browser(&mut browser).await;
            handler_task.abort();
            return Err(FetchError::Provider(format!(
                "create WebVPN login page: {e}"
            )));
        }
    };
    let mut load_events = match page.event_listener::<EventLoadEventFired>().await {
        Ok(s) => s,
        Err(e) => {
            crate::browser::close_browser(&mut browser).await;
            handler_task.abort();
            return Err(FetchError::Provider(format!("subscribe load events: {e}")));
        }
    };
    let mut nav_events = match page.event_listener::<EventFrameNavigated>().await {
        Ok(s) => s,
        Err(e) => {
            crate::browser::close_browser(&mut browser).await;
            handler_task.abort();
            return Err(FetchError::Provider(format!("subscribe nav events: {e}")));
        }
    };
    if let Err(e) = page.goto(&login_url).await {
        crate::browser::close_browser(&mut browser).await;
        handler_task.abort();
        return Err(FetchError::Provider(format!("open WebVPN login page: {e}")));
    }

    let deadline = tokio::time::Instant::now() + timeout.max(Duration::from_secs(30));
    let mut saved: Option<Vec<SavedCookie>> = None;
    loop {
        // Strictly event-driven: wake only on CDP load/nav events or deadline.
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => break,
            event = load_events.next() => {
                if event.is_none() {
                    break;
                }
            }
            event = nav_events.next() => {
                if event.is_none() {
                    break;
                }
            }
        }
        if let Ok(cookies) = browser.get_cookies().await {
            let relevant: Vec<SavedCookie> = cookies
                .into_iter()
                .filter(|c| {
                    let domain = c.domain.to_ascii_lowercase();
                    domain.trim_start_matches('.').ends_with(&webvpn_host)
                        || webvpn_host.ends_with(domain.trim_start_matches('.'))
                })
                .map(|c| SavedCookie {
                    name: c.name,
                    value: c.value,
                    domain: Some(c.domain),
                    path: Some(c.path),
                    expires_at_ms: if c.expires > 0.0 {
                        Some((c.expires * 1000.0) as u64)
                    } else {
                        None
                    },
                    secure: c.secure,
                    http_only: c.http_only,
                })
                .collect();
            let candidate_cookies = match kind {
                WebVpnKind::Wrd => {
                    let configured = config.webvpn_cookie_name.as_deref();
                    if relevant.iter().any(|c| {
                        (configured.is_some_and(|name| c.name == name)
                            || c.name.starts_with(TICKET_PREFIX))
                            && !c.value.trim().is_empty()
                    }) {
                        relevant.clone()
                    } else {
                        Vec::new()
                    }
                }
                WebVpnKind::EzProxy
                | WebVpnKind::Custom
                | WebVpnKind::Carsi
                | WebVpnKind::Shibboleth => relevant.clone(),
            };
            if candidate_cookies.is_empty() {
                continue;
            }
            let cookie_header = candidate_cookies
                .iter()
                .filter(|c| !c.name.trim().is_empty())
                .map(|c| format!("{}={}", c.name, c.value))
                .collect::<Vec<_>>()
                .join("; ");
            let valid = validate_gateway_cookies(&probe_url, &cookie_header).await;
            if valid {
                saved = Some(candidate_cookies);
                break;
            }
        }
    }
    // Thorough browser cleanup including full OS process tree kill!
    crate::browser::close_browser(&mut browser).await;
    handler_task.abort();

    let Some(cookies) = saved else {
        return Err(FetchError::Provider(format!(
            "WebVPN login timed out after {}s; complete login in the browser window or use PAPERFORGE_FETCH_WEBVPN_TICKET",
            timeout.as_secs()
        )));
    };
    let path = config.webvpn_ticket_path();
    save_cookie_file(&path, &cookies)?;
    if let Some(vault) = vault {
        let school_id = config
            .school_id
            .clone()
            .unwrap_or_else(|| default_school_id(&webvpn_host));
        let school_name = config
            .school_name
            .clone()
            .unwrap_or_else(|| default_school_name(&webvpn_host));
        let _ = vault.upsert_school_cookies(
            &school_id,
            &school_name,
            kind.as_str(),
            &base,
            &webvpn_host,
            cookies,
            Some(true),
            Some("interactive WebVPN login succeeded"),
        );
    }
    Ok(path)
}

#[cfg(feature = "browser")]
async fn validate_gateway_cookies(probe_url: &str, cookie_header: &str) -> bool {
    let Ok(client) = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
    else {
        return false;
    };
    let Ok(response) = client
        .get(probe_url)
        .header(reqwest::header::COOKIE, cookie_header)
        .timeout(Duration::from_secs(8))
        .send()
        .await
    else {
        return false;
    };
    let status = response.status().as_u16();
    if (300..400).contains(&status) {
        let Some(location) = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
        else {
            return false;
        };
        return !location.to_ascii_lowercase().contains("/login");
    }
    if status == 200 {
        if let Ok(body) = response.text().await {
            return !looks_like_login_page(body.as_bytes());
        }
    }
    false
}

/// AES-128-CFB encryption compatible with Sangfor WRD WebVPN (segment 128).
fn aes128_cfb_encrypt(key: &[u8], iv: &[u8], plain: &[u8]) -> Result<Vec<u8>> {
    if key.len() != 16 || iv.len() != 16 {
        return Err(FetchError::Config(format!(
            "WebVPN AES key/iv must be 16 bytes, got key={} iv={}",
            key.len(),
            iv.len()
        )));
    }
    let cipher = Aes128::new(GenericArray::from_slice(key));
    let mut out = Vec::with_capacity(plain.len());
    let mut feedback = [0u8; 16];
    feedback.copy_from_slice(iv);
    let mut offset = 0usize;
    while offset < plain.len() {
        let mut block = GenericArray::clone_from_slice(&feedback);
        cipher.encrypt_block(&mut block);
        let take = (plain.len() - offset).min(16);
        for i in 0..take {
            out.push(plain[offset + i] ^ block[i]);
        }
        if take == 16 {
            feedback.copy_from_slice(&out[offset..offset + 16]);
        }
        offset += take;
    }
    Ok(out)
}

pub fn encode_host(host: &str, key: &str) -> Result<String> {
    encode_host_with_iv(host, key, key)
}

pub fn encode_host_with_iv(host: &str, key: &str, iv: &str) -> Result<String> {
    let key_bytes = key.as_bytes();
    let iv_bytes = iv.as_bytes();
    let cipher = aes128_cfb_encrypt(key_bytes, iv_bytes, host.to_ascii_lowercase().as_bytes())?;
    Ok(format!("{}{}", hex::encode(iv_bytes), hex::encode(cipher)))
}

pub fn rewrite_url(real_url: &str, base: &str, key: &str, style: WebVpnUrlStyle) -> Result<String> {
    rewrite_url_with_iv(real_url, base, key, key, style)
}

pub fn rewrite_url_with_iv(
    real_url: &str,
    base: &str,
    key: &str,
    iv: &str,
    style: WebVpnUrlStyle,
) -> Result<String> {
    let parsed = url::Url::parse(real_url)?;
    let host = parsed
        .host_str()
        .ok_or_else(|| FetchError::Config("URL has no hostname".into()))?
        .to_ascii_lowercase();
    let base_trimmed = base.trim_end_matches('/');
    let base_host = url::Url::parse(base_trimmed)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()));
    if base_host.as_deref() == Some(host.as_str()) {
        return Ok(real_url.to_string());
    }
    let scheme = parsed.scheme();
    let port = parsed.port().map(|p| format!("-{p}")).unwrap_or_default();
    let encoded = encode_host_with_iv(&host, key, iv)?;
    let mut out = format!(
        "{}/{}{}/{}{}",
        base_trimmed,
        scheme,
        port,
        encoded,
        parsed.path()
    );
    if let Some(query) = parsed.query() {
        out.push('?');
        out.push_str(query);
    }
    if style == WebVpnUrlStyle::Query {
        out.push(if parsed.query().is_some() { '&' } else { '?' });
        out.push_str("vpn-12-o2-");
        out.push_str(&host);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_zju_host_with_wrd_key() {
        assert_eq!(
            encode_host("www.nature.com", "wrdvpnisthebest!").unwrap(),
            "77726476706e69737468656265737421e7e056d229317c456c0dc7af9758"
        );
    }

    #[test]
    fn rejects_atrust_portal_as_wrd_webvpn() {
        let mut config = Config::default();
        config.webvpn_base = "https://vpn.zju.edu.cn".into();
        config.webvpn_kind = "wrd".into();
        assert!(InstitutionClient::new(&config).is_err());
    }

    #[test]
    fn rewrites_and_preserves_gateway_url() {
        let rewritten = rewrite_url(
            "https://link.springer.com/article/10.1007/test?x=1",
            "https://webvpn.zju.edu.cn",
            "wrdvpnisthebest!",
            WebVpnUrlStyle::Query,
        )
        .unwrap();
        assert!(rewritten.starts_with("https://webvpn.zju.edu.cn/https/"));
        assert!(rewritten.ends_with("?x=1&vpn-12-o2-link.springer.com"));
        assert_eq!(
            rewrite_url(
                &rewritten,
                "https://webvpn.zju.edu.cn",
                "wrdvpnisthebest!",
                WebVpnUrlStyle::Query
            )
            .unwrap(),
            rewritten
        );
    }

    #[test]
    fn maps_linkinghub_to_sciencedirect() {
        assert_eq!(
            translate_publisher_target(
                "https://linkinghub.elsevier.com/retrieve/pii/S1479666X17300884"
            ),
            "https://www.sciencedirect.com/science/article/pii/S1479666X17300884"
        );
    }

    #[test]
    fn detects_login_interstitial() {
        assert!(looks_like_login_page(
            b"<form id=\"form\" name=\"_csrf\" value=\"x\"><div id=\"login\"></div></form>"
        ));
        assert!(!looks_like_login_page(
            b"<html><article>paper body</article></html>"
        ));
    }

    #[test]
    fn classifies_gateway_responses_honestly() {
        assert_eq!(
            classify_gateway_response(
                406,
                "https://webvpn.zju.edu.cn/https/abc",
                b"Access Blocked"
            ),
            GatewayResponseClass::PublisherBlockedOnWebVpn
        );
        assert_eq!(
            classify_gateway_response(503, "https://webvpn.zju.edu.cn/", b"Service Unavailable"),
            GatewayResponseClass::TransientError
        );
        assert_eq!(
            classify_gateway_response(200, "https://webvpn.zju.edu.cn/login", b"<html></html>"),
            GatewayResponseClass::SessionExpired
        );
        assert_eq!(
            classify_gateway_response(200, "https://webvpn.zju.edu.cn/", b"<html>Portal</html>"),
            GatewayResponseClass::Valid
        );
    }

    #[test]
    fn publisher_webvpn_block_does_not_poison_gateway_or_other_publishers() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("webvpn.json");
        save_cookie_file(
            &file,
            &[SavedCookie::simple(
                "wengine_vpn_ticketwebvpn_zju_edu_cn",
                "valid-ticket-12345",
                Some(".webvpn.zju.edu.cn".into()),
                Some("/".into()),
            )],
        )
        .unwrap();
        let mut config = Config::default();
        config.data_dir = dir.path().to_path_buf();
        config.webvpn_base = "https://webvpn.zju.edu.cn".into();
        config.webvpn_ticket_file = Some(file);
        config.institution_enabled = true;
        config.institution_mode = "auto".into();
        let client = InstitutionClient::new(&config).unwrap();

        client.mark_publisher_webvpn_blocked("link.springer.com", "HTTP 406 Access Blocked");
        assert!(client.is_publisher_webvpn_blocked("link.springer.com"));
        assert!(!client.is_publisher_webvpn_blocked("onlinelibrary.wiley.com"));
        assert!(client.webvpn_ready());
        assert_ne!(client.session_valid(), Some(false));
    }

    #[test]
    fn rewrites_ezproxy_and_custom_templates() {
        let mut config = Config::default();
        config.institution_enabled = true;
        config.webvpn_base = "https://ezproxy.example.edu".into();
        config.webvpn_kind = "ezproxy".into();
        let client = InstitutionClient::new(&config).unwrap();
        let rewritten = client
            .rewrite_url("https://link.springer.com/article/10.1007/test")
            .unwrap();
        assert_eq!(
            rewritten,
            "https://ezproxy.example.edu/login?url=https%3A%2F%2Flink.springer.com%2Farticle%2F10.1007%2Ftest"
        );

        config.webvpn_kind = "custom".into();
        config.webvpn_template = Some("{base}/proxy?host={host}&target={url_encoded}".into());
        let custom = InstitutionClient::new(&config).unwrap();
        let rewritten = custom.rewrite_url("https://example.org/a b").unwrap();
        assert!(rewritten.starts_with("https://ezproxy.example.edu/proxy?host=example.org&target="));
        assert!(rewritten.contains("%2F"));
    }

    #[tokio::test]
    async fn reloads_auth_on_file_change_and_dedupes_expiry() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("webvpn.json");
        let mut config = Config::default();
        config.data_dir = dir.path().to_path_buf();
        config.webvpn_base = "https://webvpn.example.edu".into();
        config.webvpn_ticket_file = Some(file.clone());
        config.institution_enabled = true;
        config.institution_mode = "auto".into();
        let client = InstitutionClient::new(&config).unwrap();
        assert!(!client.ticket_present());
        save_cookie_file(
            &file,
            &[SavedCookie::simple(
                "wengine_vpn_ticketwebvpn_example_edu",
                "first-ticket",
                None,
                Some("/".into()),
            )],
        )
        .unwrap();
        assert!(client.reload_auth().await.unwrap());
        assert!(client.ticket_present());
        assert_eq!(client.effective_mode(), InstitutionMode::WebVpn);
        assert!(client.mark_session_expired(Some("10.1/x"), "expired"));
        assert!(!client.mark_session_expired(Some("10.1/x"), "expired"));
        assert_eq!(client.session_valid(), Some(false));
        // In Auto mode, expired WebVPN falls back to Direct instead of blocking campus access!
        assert_eq!(client.effective_mode(), InstitutionMode::Direct);

        std::thread::sleep(Duration::from_millis(20));
        save_cookie_file(
            &file,
            &[SavedCookie::simple(
                "wengine_vpn_ticketwebvpn_example_edu",
                "second-ticket-longer",
                None,
                Some("/".into()),
            )],
        )
        .unwrap();
        assert!(client.sync_auth_if_changed());
        assert!(client.ticket_present());
        assert_eq!(client.session_valid(), None);
        assert!(client
            .cookie_header()
            .unwrap()
            .contains("second-ticket-longer"));
    }

    #[test]
    fn loads_cookie_json_and_modes() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("webvpn.json");
        save_cookie_file(
            &file,
            &[SavedCookie::simple(
                "wengine_vpn_ticketwebvpn_zju_edu_cn",
                "test-ticket",
                Some(".webvpn.zju.edu.cn".into()),
                Some("/".into()),
            )],
        )
        .unwrap();
        let mut config = Config::default();
        config.data_dir = dir.path().to_path_buf();
        config.webvpn_base = "https://webvpn.zju.edu.cn".into();
        config.webvpn_ticket_file = Some(file);
        config.institution_enabled = true;
        let client = InstitutionClient::new(&config).unwrap();
        assert!(client.webvpn_ready());
        assert_eq!(
            client.cookie_header().unwrap(),
            "wengine_vpn_ticketwebvpn_zju_edu_cn=test-ticket"
        );
    }

    #[test]
    fn rewrites_ezproxy_host_dashed_and_carsi_wayfless() {
        let mut config = Config::default();
        config.institution_enabled = true;
        config.webvpn_kind = "ezproxy".into();
        config.webvpn_base = "https://ezproxy.example.edu".into();
        config.webvpn_template = Some("https://{host_dashed}.ezproxy.example.edu{path}".into());
        let ez = InstitutionClient::new(&config).unwrap();
        assert_eq!(
            ez.rewrite_url("https://onlinelibrary.wiley.com/doi/pdf/10.1002/x?a=1")
                .unwrap(),
            "https://onlinelibrary-wiley-com.ezproxy.example.edu/doi/pdf/10.1002/x?a=1"
        );

        let carsi_url = carsi_wayfless_url(
            "https://www.sciencedirect.com/science/article/pii/S1479666X17300884",
            "https://idp.zju.edu.cn/idp/shibboleth",
        )
        .unwrap();
        assert!(carsi_url.starts_with("https://www.sciencedirect.com/user/institution/login?"));
        assert!(carsi_url.contains("entityID=https%3A%2F%2Fidp.zju.edu.cn"));

        assert!(!search_school_presets(Some("zju")).is_empty());
    }

    #[test]
    fn default_config_does_not_hardcode_zju() {
        let cfg = Config::default();
        assert!(cfg.webvpn_base.is_empty());
        let client = InstitutionClient::new(&cfg).expect("unconfigured client constructs cleanly");
        assert!(!client.is_webvpn_configured());
        assert!(!client.webvpn_ready());
        assert_eq!(client.effective_mode(), InstitutionMode::Direct);
        assert!(client
            .rewrite_url("https://www.nature.com/articles/1")
            .is_err());
    }
}
