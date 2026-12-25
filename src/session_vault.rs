//! Personal persistent session & cookie vault for PaperForge-fetch.
//!
//! Stores per-school WebVPN gateway cookies/tickets and per-publisher
//! authenticated browser session cookies so that once a user completes a
//! legitimate one-shot login/SSO/challenge, subsequent downloads across the
//! same school or publisher succeed smoothly without re-prompting or spawning
//! additional browsers.
//!
//! Strict compliance & security guarantees:
//! - NEVER stores user passwords or login credentials — only HTTP session
//!   cookies / gateway tickets.
//! - Atomic file writes (temp file in same dir + restricted permissions +
//!   atomic rename) so concurrent readers never see torn JSON.
//! - Secret redaction: `Debug` implementations and exported summaries NEVER
//!   expose cookie values or ticket strings.
//! - File-stamp hot reload (`sync_if_changed`) + explicit `reload()` for
//!   daemon `ReloadAuth`.

use crate::error::{FetchError, Result};
#[cfg(windows)]
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

pub const TICKET_PREFIX: &str = "wengine_vpn_ticket";
const VAULT_SCHEMA_VERSION: u32 = 1;
const VAULT_ENVELOPE_SCHEMA: u32 = 2;
const VAULT_PROTECTION_DPAPI: &str = "windows_dpapi_user";

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// A persisted HTTP cookie (bearer session token; NEVER a password).
/// Its `Debug` implementation intentionally redacts `value`.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedCookie {
    pub name: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
    #[serde(default)]
    pub secure: bool,
    #[serde(default)]
    pub http_only: bool,
}

impl SavedCookie {
    pub fn simple(
        name: impl Into<String>,
        value: impl Into<String>,
        domain: Option<String>,
        path: Option<String>,
    ) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
            domain,
            path: path.or_else(|| Some("/".to_string())),
            expires_at_ms: None,
            secure: false,
            http_only: false,
        }
    }

    pub fn is_expired(&self, now_epoch_ms: u64) -> bool {
        self.expires_at_ms
            .is_some_and(|exp| exp > 0 && exp <= now_epoch_ms)
    }

    pub fn matches_host(&self, host: &str) -> bool {
        let host = host.trim().to_ascii_lowercase();
        let Some(domain) = self.domain.as_deref() else {
            return true;
        };
        domain_matches_host(domain, &host)
    }
}

impl fmt::Debug for SavedCookie {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SavedCookie")
            .field("name", &self.name)
            .field("value", &"<redacted>")
            .field("domain", &self.domain)
            .field("path", &self.path)
            .field("expires_at_ms", &self.expires_at_ms)
            .field("secure", &self.secure)
            .field("http_only", &self.http_only)
            .finish()
    }
}

/// Persisted gateway cookies for one school/institution WebVPN profile.
#[derive(Clone, Serialize, Deserialize)]
pub struct SchoolSession {
    pub school_id: String,
    pub display_name: String,
    pub kind: String,
    pub base_url: String,
    pub host: String,
    #[serde(default)]
    pub cookies: Vec<SavedCookie>,
    #[serde(default)]
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_verified_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_valid: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_message: Option<String>,
}

impl fmt::Debug for SchoolSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SchoolSession")
            .field("school_id", &self.school_id)
            .field("display_name", &self.display_name)
            .field("kind", &self.kind)
            .field("base_url", &self.base_url)
            .field("host", &self.host)
            .field("cookie_count", &self.cookies.len())
            .field("session_valid", &self.session_valid)
            .field("updated_at_ms", &self.updated_at_ms)
            .finish()
    }
}

/// Persisted cookies for one publisher domain/site (e.g., `sciencedirect.com`).
#[derive(Clone, Serialize, Deserialize)]
pub struct PublisherSession {
    pub publisher: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub domains: Vec<String>,
    #[serde(default)]
    pub cookies: Vec<SavedCookie>,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_verified_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_valid: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_message: Option<String>,
}

impl fmt::Debug for PublisherSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PublisherSession")
            .field("publisher", &self.publisher)
            .field("display_name", &self.display_name)
            .field("domains", &self.domains)
            .field("cookie_count", &self.cookies.len())
            .field("source", &self.source)
            .field("session_valid", &self.session_valid)
            .field("updated_at_ms", &self.updated_at_ms)
            .finish()
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct VaultFile {
    schema: u32,
    updated_at_ms: u64,
    #[serde(default)]
    schools: BTreeMap<String, SchoolSession>,
    #[serde(default)]
    publishers: BTreeMap<String, PublisherSession>,
}

#[derive(Clone, Serialize, Deserialize)]
struct EncryptedVaultEnvelope {
    schema: u32,
    encrypted: bool,
    protection: String,
    payload: String,
}

#[cfg(windows)]
mod dpapi {
    use std::ffi::c_void;

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;
    const ENTROPY: &[u8] = b"paperforge-fetch.session-vault.v2";

    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    extern "system" {
        fn CryptProtectData(
            p_data_in: *const DataBlob,
            sz_data_descr: *const u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *const c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
        fn CryptUnprotectData(
            p_data_in: *const DataBlob,
            ppsz_data_descr: *mut *mut u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *const c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
    }

    fn blob(bytes: &[u8]) -> DataBlob {
        DataBlob {
            cb_data: bytes.len() as u32,
            pb_data: bytes.as_ptr() as *mut u8,
        }
    }

    fn take_out(out: DataBlob) -> Result<Vec<u8>, String> {
        if out.pb_data.is_null() || out.cb_data == 0 {
            return Err("DPAPI returned an empty buffer".into());
        }
        let bytes =
            unsafe { std::slice::from_raw_parts(out.pb_data, out.cb_data as usize).to_vec() };
        unsafe {
            LocalFree(out.pb_data as *mut c_void);
        }
        Ok(bytes)
    }

    pub fn protect(plain: &[u8]) -> Result<Vec<u8>, String> {
        let input = blob(plain);
        let entropy = blob(ENTROPY);
        let mut out = DataBlob {
            cb_data: 0,
            pb_data: std::ptr::null_mut(),
        };
        let ok = unsafe {
            CryptProtectData(
                &input,
                std::ptr::null(),
                &entropy,
                std::ptr::null_mut(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            return Err(format!(
                "CryptProtectData failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        take_out(out)
    }

    pub fn unprotect(cipher: &[u8]) -> Result<Vec<u8>, String> {
        let input = blob(cipher);
        let entropy = blob(ENTROPY);
        let mut out = DataBlob {
            cb_data: 0,
            pb_data: std::ptr::null_mut(),
        };
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                &entropy,
                std::ptr::null_mut(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            return Err(format!(
                "CryptUnprotectData failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        take_out(out)
    }
}

impl Default for VaultFile {
    fn default() -> Self {
        Self {
            schema: VAULT_SCHEMA_VERSION,
            updated_at_ms: 0,
            schools: BTreeMap::new(),
            publishers: BTreeMap::new(),
        }
    }
}

/// Redacted summary of one school session — safe for UI, CLI, logs, and snapshots.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct SchoolSessionSummary {
    pub school_id: String,
    pub display_name: String,
    pub kind: String,
    pub base_url: String,
    pub host: String,
    pub cookie_count: usize,
    pub has_ticket: bool,
    pub session_valid: Option<bool>,
    pub state: String,
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_verified_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_message: Option<String>,
}

/// Redacted summary of one publisher session — safe for UI, CLI, logs, and snapshots.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct PublisherSessionSummary {
    pub publisher: String,
    pub display_name: String,
    pub domains: Vec<String>,
    pub cookie_count: usize,
    pub source: String,
    pub session_valid: Option<bool>,
    pub state: String,
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_verified_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_message: Option<String>,
}

/// Complete redacted vault summary exposed to RuntimeSnapshot, HUD, and CLI.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct SessionVaultSummary {
    pub vault_path: String,
    pub schools: Vec<SchoolSessionSummary>,
    pub publishers: Vec<PublisherSessionSummary>,
    pub total_schools: usize,
    pub total_publishers: usize,
    pub updated_at_ms: u64,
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
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some(FileStamp {
        len: metadata.len(),
        mtime_ns,
    })
}

struct VaultInner {
    path: PathBuf,
    data: VaultFile,
    stamp: Option<FileStamp>,
}

/// Thread-safe handle to the personal persistent session & cookie vault.
#[derive(Clone)]
pub struct SessionVault {
    inner: Arc<Mutex<VaultInner>>,
}

impl fmt::Debug for SessionVault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let summary = self.summary();
        f.debug_struct("SessionVault")
            .field("vault_path", &summary.vault_path)
            .field("total_schools", &summary.total_schools)
            .field("total_publishers", &summary.total_publishers)
            .finish()
    }
}

impl SessionVault {
    /// Open or initialize the vault at `path`. Missing files start empty without
    /// creating a file until the first mutation is saved.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        sweep_stale_secret_tmps(&path, std::time::Duration::from_secs(60));
        let (data, stamp) = load_vault_file(&path)?;
        Ok(Self {
            inner: Arc::new(Mutex::new(VaultInner { path, data, stamp })),
        })
    }

    pub fn path(&self) -> PathBuf {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .path
            .clone()
    }

    /// Hot-reload if the backing vault file changed on disk since our last read/write.
    pub fn sync_if_changed(&self) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let current = file_stamp(&inner.path);
        if current == inner.stamp {
            return false;
        }
        match load_vault_file(&inner.path) {
            Ok((data, stamp)) => {
                inner.data = data;
                inner.stamp = stamp;
                true
            }
            Err(_) => false,
        }
    }

    /// Unconditionally reload the vault from disk (called on `ReloadAuth`).
    pub fn reload(&self) -> Result<SessionVaultSummary> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (data, stamp) = load_vault_file(&inner.path)?;
        inner.data = data;
        inner.stamp = stamp;
        Ok(build_summary(&inner.path, &inner.data))
    }

    /// Persist gateway cookies for a school/WebVPN profile. Never stores passwords.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_school_cookies(
        &self,
        school_id: &str,
        display_name: &str,
        kind: &str,
        base_url: &str,
        host: &str,
        cookies: Vec<SavedCookie>,
        session_valid: Option<bool>,
        message: Option<&str>,
    ) -> Result<SessionVaultSummary> {
        let key = canonical_key(school_id);
        let sanitized = sanitize_cookies(cookies);
        let now = now_ms();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = SchoolSession {
            school_id: key.clone(),
            display_name: if display_name.trim().is_empty() {
                host.to_string()
            } else {
                display_name.trim().to_string()
            },
            kind: kind.trim().to_ascii_lowercase(),
            base_url: base_url.trim_end_matches('/').to_string(),
            host: host.trim().to_ascii_lowercase(),
            cookies: sanitized,
            updated_at_ms: now,
            last_verified_at_ms: (session_valid == Some(true)).then_some(now),
            session_valid,
            last_message: message.map(ToString::to_string),
        };
        inner.data.schools.insert(key, entry);
        inner.data.updated_at_ms = now;
        save_vault_atomic(&inner.path, &inner.data)?;
        inner.stamp = file_stamp(&inner.path);
        Ok(build_summary(&inner.path, &inner.data))
    }

    /// Update validity state for a school session without modifying its cookies.
    pub fn mark_school_status(
        &self,
        school_id: &str,
        session_valid: Option<bool>,
        message: Option<&str>,
    ) -> Result<SessionVaultSummary> {
        let key = canonical_key(school_id);
        let now = now_ms();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = inner.data.schools.get_mut(&key) {
            entry.session_valid = session_valid;
            if session_valid == Some(true) {
                entry.last_verified_at_ms = Some(now);
            }
            if let Some(msg) = message {
                entry.last_message = Some(msg.to_string());
            }
            entry.updated_at_ms = now;
            inner.data.updated_at_ms = now;
            save_vault_atomic(&inner.path, &inner.data)?;
            inner.stamp = file_stamp(&inner.path);
        }
        Ok(build_summary(&inner.path, &inner.data))
    }

    /// Persist authenticated session cookies for a publisher (e.g., after a
    /// one-shot manual unlock in the browser). Never stores passwords.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_publisher_cookies(
        &self,
        publisher: &str,
        display_name: &str,
        domains: Vec<String>,
        cookies: Vec<SavedCookie>,
        source: &str,
        session_valid: Option<bool>,
        message: Option<&str>,
    ) -> Result<SessionVaultSummary> {
        let key = canonical_publisher_key(publisher);
        let sanitized = sanitize_cookies(cookies);
        let now = now_ms();
        let mut normalized_domains: Vec<String> = domains
            .into_iter()
            .map(|d| d.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|d| !d.is_empty())
            .collect();
        for cookie in &sanitized {
            if let Some(domain) = cookie.domain.as_deref() {
                let d = domain.trim().trim_start_matches('.').to_ascii_lowercase();
                if !d.is_empty() && !normalized_domains.contains(&d) {
                    normalized_domains.push(d);
                }
            }
        }
        if normalized_domains.is_empty() && key.contains('.') {
            normalized_domains.push(key.clone());
        }
        normalized_domains.sort();
        normalized_domains.dedup();

        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = PublisherSession {
            publisher: key.clone(),
            display_name: if display_name.trim().is_empty() {
                key.clone()
            } else {
                display_name.trim().to_string()
            },
            domains: normalized_domains,
            cookies: sanitized,
            source: source.to_string(),
            updated_at_ms: now,
            last_verified_at_ms: (session_valid == Some(true)).then_some(now),
            session_valid,
            last_message: message.map(ToString::to_string),
        };
        inner.data.publishers.insert(key, entry);
        inner.data.updated_at_ms = now;
        save_vault_atomic(&inner.path, &inner.data)?;
        inner.stamp = file_stamp(&inner.path);
        Ok(build_summary(&inner.path, &inner.data))
    }

    pub fn mark_publisher_status(
        &self,
        publisher: &str,
        session_valid: Option<bool>,
        message: Option<&str>,
    ) -> Result<SessionVaultSummary> {
        let key = canonical_publisher_key(publisher);
        let now = now_ms();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = inner.data.publishers.get_mut(&key) {
            entry.session_valid = session_valid;
            if session_valid == Some(true) {
                entry.last_verified_at_ms = Some(now);
            }
            if let Some(msg) = message {
                entry.last_message = Some(msg.to_string());
            }
            entry.updated_at_ms = now;
            inner.data.updated_at_ms = now;
            save_vault_atomic(&inner.path, &inner.data)?;
            inner.stamp = file_stamp(&inner.path);
        }
        Ok(build_summary(&inner.path, &inner.data))
    }

    /// Retrieve persisted cookies for a school by `school_id` or host.
    pub fn school_cookies(&self, school_id_or_host: &str) -> Vec<SavedCookie> {
        self.sync_if_changed();
        let needle = canonical_key(school_id_or_host);
        let now = now_ms();
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let found = inner.data.schools.get(&needle).or_else(|| {
            inner
                .data
                .schools
                .values()
                .find(|s| s.host.eq_ignore_ascii_case(school_id_or_host.trim()))
        });
        found
            .map(|s| {
                s.cookies
                    .iter()
                    .filter(|c| !c.is_expired(now))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Return the persisted `session_valid` state for a school when the
    /// loaded cookies still match the vault's stored cookies (so fresh tickets
    /// override a prior expired flag, while unchanged expired tickets stay
    /// marked expired across CLI invocations).
    pub fn school_session_valid_if_matching(
        &self,
        school_id_or_host: &str,
        loaded_cookies: &[SavedCookie],
    ) -> Option<bool> {
        self.sync_if_changed();
        let needle = canonical_key(school_id_or_host);
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let found = inner.data.schools.get(&needle).or_else(|| {
            inner
                .data
                .schools
                .values()
                .find(|s| s.host.eq_ignore_ascii_case(school_id_or_host.trim()))
        })?;
        let valid = found.session_valid?;
        if loaded_cookies.is_empty() || found.cookies.is_empty() {
            return None;
        }
        let matches = found.cookies.iter().any(|stored| {
            loaded_cookies
                .iter()
                .any(|c| c.name == stored.name && c.value == stored.value)
        });
        matches.then_some(valid)
    }

    /// Return whether we already hold a non-empty, non-expired, non-invalidated
    /// publisher session covering `host_or_publisher`.
    pub fn has_valid_publisher_session(&self, host_or_publisher: &str) -> bool {
        self.sync_if_changed();
        let needle = host_or_publisher.trim().to_ascii_lowercase();
        let canonical = canonical_publisher_key(&needle);
        let now = now_ms();
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.data.publishers.values().any(|entry| {
            if entry.session_valid == Some(false) {
                return false;
            }
            let domain_hit = entry.publisher == canonical
                || entry
                    .domains
                    .iter()
                    .any(|d| domain_matches_host(d, &needle) || domain_matches_host(&needle, d));
            domain_hit && entry.cookies.iter().any(|c| !c.is_expired(now))
        })
    }

    /// Populate a `reqwest::cookie::Jar` with all non-expired, non-invalidated
    /// school and publisher cookies from the vault.
    pub fn populate_cookie_jar(&self, jar: &reqwest::cookie::Jar) {
        self.sync_if_changed();
        let now = now_ms();
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for school in inner.data.schools.values() {
            if school.session_valid == Some(false) {
                continue;
            }
            if let Ok(base_url) = url::Url::parse(&school.base_url) {
                add_cookies_to_jar(jar, &base_url, &school.host, &school.cookies, now);
            }
        }
        for publisher in inner.data.publishers.values() {
            if publisher.session_valid == Some(false) {
                continue;
            }
            for cookie in &publisher.cookies {
                if cookie.is_expired(now) || cookie.name.trim().is_empty() {
                    continue;
                }
                let domain = cookie
                    .domain
                    .as_deref()
                    .map(|d| d.trim().trim_start_matches('.'))
                    .filter(|d| !d.is_empty())
                    .or_else(|| publisher.domains.first().map(String::as_str))
                    .unwrap_or(publisher.publisher.as_str());
                if !domain.contains('.') {
                    continue;
                }
                if let Ok(target_url) = url::Url::parse(&format!("https://{domain}/")) {
                    add_cookies_to_jar(jar, &target_url, domain, std::slice::from_ref(cookie), now);
                }
            }
        }
    }

    /// Build a `Cookie` header value matching `target_url` from persisted
    /// publisher & school sessions. Callers must NEVER log the returned value.
    pub fn cookie_header_for_url(&self, target_url: &str) -> Option<String> {
        self.sync_if_changed();
        let parsed = url::Url::parse(target_url).ok()?;
        let host = parsed.host_str()?.to_ascii_lowercase();
        let now = now_ms();
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut pairs: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();

        for school in inner.data.schools.values() {
            if school.session_valid == Some(false) {
                continue;
            }
            if domain_matches_host(&school.host, &host) {
                for c in &school.cookies {
                    if !c.is_expired(now)
                        && !c.name.trim().is_empty()
                        && c.matches_host(&host)
                        && seen.insert(c.name.clone())
                    {
                        pairs.push(format!("{}={}", c.name, c.value));
                    }
                }
            }
        }
        for publisher in inner.data.publishers.values() {
            if publisher.session_valid == Some(false) {
                continue;
            }
            let domain_hit = publisher
                .domains
                .iter()
                .any(|d| domain_matches_host(d, &host));
            if !domain_hit {
                continue;
            }
            for c in &publisher.cookies {
                if !c.is_expired(now)
                    && !c.name.trim().is_empty()
                    && c.matches_host(&host)
                    && seen.insert(c.name.clone())
                {
                    pairs.push(format!("{}={}", c.name, c.value));
                }
            }
        }
        if pairs.is_empty() {
            None
        } else {
            Some(pairs.join("; "))
        }
    }

    /// Return a secret-free summary suitable for RuntimeSnapshot, HUD, and logs.
    pub fn summary(&self) -> SessionVaultSummary {
        self.sync_if_changed();
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        build_summary(&inner.path, &inner.data)
    }

    /// Redact any known secret cookie/ticket values currently stored in the vault
    /// from an arbitrary log or error string.
    pub fn redact_secrets(&self, input: &str) -> String {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = input.to_string();
        for school in inner.data.schools.values() {
            for cookie in &school.cookies {
                if cookie.value.len() >= 6 && out.contains(&cookie.value) {
                    out = out.replace(&cookie.value, "<redacted>");
                }
            }
        }
        for publisher in inner.data.publishers.values() {
            for cookie in &publisher.cookies {
                if cookie.value.len() >= 6 && out.contains(&cookie.value) {
                    out = out.replace(&cookie.value, "<redacted>");
                }
            }
        }
        out
    }

    /// Clear a school or publisher entry (e.g., when the user resets a session).
    pub fn remove_publisher(&self, publisher: &str) -> Result<SessionVaultSummary> {
        let key = canonical_publisher_key(publisher);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.data.publishers.remove(&key);
        inner.data.updated_at_ms = now_ms();
        save_vault_atomic(&inner.path, &inner.data)?;
        inner.stamp = file_stamp(&inner.path);
        Ok(build_summary(&inner.path, &inner.data))
    }

    /// User-initiated import of a standard Netscape `cookies.txt` file exported
    /// from the user's own browser. NEVER auto-reads Chrome's SQLite cookie DB.
    /// Rejects password-named fields and persists atomically into `SessionVault`.
    pub fn import_netscape_cookies_txt(
        &self,
        raw_txt: &str,
        default_label: &str,
    ) -> Result<SessionVaultSummary> {
        let mut by_domain: BTreeMap<String, Vec<SavedCookie>> = BTreeMap::new();
        for line in raw_txt.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let cols: Vec<&str> = trimmed.split('\t').collect();
            if cols.len() < 7 {
                continue;
            }
            let domain = cols[0].trim();
            let path = cols[2].trim();
            let secure = cols[3].trim().eq_ignore_ascii_case("TRUE");
            let expires_secs = cols[4].trim().parse::<u64>().unwrap_or(0);
            let name = cols[5].trim();
            let value = cols[6].trim();
            if domain.is_empty() || name.is_empty() || value.is_empty() {
                continue;
            }
            let key = canonical_publisher_key(domain);
            by_domain.entry(key).or_default().push(SavedCookie {
                name: name.to_string(),
                value: value.to_string(),
                domain: Some(domain.to_string()),
                path: Some(if path.is_empty() { "/" } else { path }.to_string()),
                expires_at_ms: (expires_secs > 0).then(|| expires_secs.saturating_mul(1000)),
                secure,
                http_only: false,
            });
        }
        if by_domain.is_empty() {
            return Err(FetchError::InvalidInput(
                "no valid cookies found in Netscape cookies.txt".into(),
            ));
        }
        let mut last_summary = self.summary();
        for (domain_key, cookies) in by_domain {
            let label = if default_label.trim().is_empty() {
                domain_key.clone()
            } else {
                format!("{default_label} ({domain_key})")
            };
            last_summary = self.upsert_publisher_cookies(
                &domain_key,
                &label,
                vec![domain_key.clone()],
                cookies,
                "cookies_txt_import",
                Some(true),
                Some("imported from user-provided Netscape cookies.txt"),
            )?;
        }
        Ok(last_summary)
    }
}

/// Normalize a host or publisher label to a stable vault key.
pub fn canonical_publisher_key(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap_or(raw)
        .trim_start_matches('.')
        .to_ascii_lowercase();
    let trimmed = trimmed.strip_prefix("www.").unwrap_or(&trimmed);
    if trimmed.is_empty() {
        "unknown".to_string()
    } else {
        trimmed.to_string()
    }
}

fn canonical_key(raw: &str) -> String {
    let k = raw.trim().to_ascii_lowercase();
    if k.is_empty() {
        "default".to_string()
    } else {
        k
    }
}

pub fn domain_matches_host(cookie_domain: &str, host: &str) -> bool {
    let domain = cookie_domain
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase();
    let host = host.trim().trim_start_matches('.').to_ascii_lowercase();
    if domain.is_empty() || host.is_empty() {
        return false;
    }
    host == domain || host.ends_with(&format!(".{domain}"))
}

/// Strip empty names and refuse to persist anything that looks like a raw
/// user password field.
fn sanitize_cookies(cookies: Vec<SavedCookie>) -> Vec<SavedCookie> {
    let mut out: Vec<SavedCookie> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for mut cookie in cookies {
        cookie.name = cookie.name.trim().to_string();
        if cookie.name.is_empty() || cookie.value.trim().is_empty() {
            continue;
        }
        let lower_name = cookie.name.to_ascii_lowercase();
        if matches!(
            lower_name.as_str(),
            "password" | "passwd" | "user_password" | "login_password" | "pwd"
        ) {
            continue;
        }
        let dom_key = cookie
            .domain
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if seen.insert((cookie.name.clone(), dom_key)) {
            out.push(cookie);
        }
    }
    out
}

fn add_cookies_to_jar(
    jar: &reqwest::cookie::Jar,
    url: &url::Url,
    fallback_domain: &str,
    cookies: &[SavedCookie],
    now: u64,
) {
    let secure_flag = if url.scheme() == "https" {
        "; Secure"
    } else {
        ""
    };
    for cookie in cookies {
        if cookie.name.trim().is_empty() || cookie.is_expired(now) {
            continue;
        }
        let domain = cookie
            .domain
            .as_deref()
            .map(|d| d.trim().trim_start_matches('.'))
            .filter(|d| !d.is_empty())
            .unwrap_or(fallback_domain);
        let path = cookie.path.as_deref().unwrap_or("/");
        let line = format!(
            "{}={}; Domain={}; Path={}{}",
            cookie.name, cookie.value, domain, path, secure_flag
        );
        jar.add_cookie_str(&line, url);
    }
}

fn load_vault_file(path: &Path) -> Result<(VaultFile, Option<FileStamp>)> {
    if !path.exists() {
        return Ok((VaultFile::default(), None));
    }
    let bytes = read_secret_file_bytes(path)?;
    let raw = String::from_utf8(bytes).map_err(|e| {
        FetchError::Config(format!("invalid session vault {}: {e}", path.display()))
    })?;
    if raw.trim().is_empty() {
        return Ok((VaultFile::default(), file_stamp(path)));
    }
    let parsed: VaultFile = serde_json::from_str(&raw).map_err(|e| {
        FetchError::Config(format!("invalid session vault {}: {e}", path.display()))
    })?;
    Ok((parsed, file_stamp(path)))
}

fn decrypt_secret_payload(raw: &[u8], path: &Path) -> Result<Vec<u8>> {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(raw) else {
        return Ok(raw.to_vec());
    };
    if value.get("encrypted").and_then(|v| v.as_bool()) != Some(true) {
        return Ok(raw.to_vec());
    }
    let envelope: EncryptedVaultEnvelope = serde_json::from_value(value).map_err(|e| {
        FetchError::Config(format!(
            "invalid encrypted secret file {}: {e}",
            path.display()
        ))
    })?;
    if envelope.schema != VAULT_ENVELOPE_SCHEMA {
        return Err(FetchError::Config(format!(
            "unsupported secret file schema {} in {}",
            envelope.schema,
            path.display()
        )));
    }
    if envelope.protection != VAULT_PROTECTION_DPAPI {
        return Err(FetchError::Config(format!(
            "unsupported secret file protection '{}' in {}",
            envelope.protection,
            path.display()
        )));
    }
    #[cfg(windows)]
    {
        let cipher = BASE64.decode(envelope.payload.as_bytes()).map_err(|e| {
            FetchError::Config(format!(
                "invalid encrypted secret file {}: {e}",
                path.display()
            ))
        })?;
        dpapi::unprotect(&cipher).map_err(|e| {
            FetchError::Config(format!(
                "cannot decrypt secret file {}: {e}",
                path.display()
            ))
        })
    }
    #[cfg(not(windows))]
    {
        let _ = envelope;
        Err(FetchError::Config(format!(
            "secret file {} is protected with Windows DPAPI and cannot be decrypted on this platform",
            path.display()
        )))
    }
}

/// Read a secret JSON/file written by `write_secret_file_atomic`, transparently
/// decrypting the Windows DPAPI envelope and accepting legacy plaintext files.
pub fn read_secret_file_bytes(path: &Path) -> Result<Vec<u8>> {
    let raw = std::fs::read(path)?;
    decrypt_secret_payload(&raw, path)
}

/// Write any cookie/vault JSON atomically with restricted file permissions and
/// Windows DPAPI at-rest encryption.
pub fn write_secret_file_atomic(path: &Path, content: &[u8]) -> Result<()> {
    let content = {
        #[cfg(windows)]
        {
            let cipher = dpapi::protect(content)
                .map_err(|e| FetchError::Config(format!("cannot encrypt secret file: {e}")))?;
            let envelope = EncryptedVaultEnvelope {
                schema: VAULT_ENVELOPE_SCHEMA,
                encrypted: true,
                protection: VAULT_PROTECTION_DPAPI.to_string(),
                payload: BASE64.encode(cipher),
            };
            serde_json::to_vec_pretty(&envelope)?
        }
        #[cfg(not(windows))]
        {
            content.to_vec()
        }
    };
    write_secret_file_atomic_raw(path, &content)
}

#[cfg(windows)]
fn run_icacls_restrict(path: &Path, principal: &str) -> std::io::Result<std::process::ExitStatus> {
    use std::os::windows::process::CommandExt;
    use std::process::Stdio;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new("icacls")
        .arg(path)
        .args(["/inheritance:r", "/grant:r"])
        .arg(format!("{principal}:F"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status()
}

struct TempSecretFileGuard(Option<PathBuf>);

impl TempSecretFileGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn defuse(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempSecretFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Remove orphaned `.{filename}.*.tmp` files left behind by interrupted/failed
/// atomic writes without touching active files newer than `max_age`.
pub fn sweep_stale_secret_tmps(path: &Path, max_age: std::time::Duration) {
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return;
    };
    if !parent.is_dir() {
        return;
    }
    let Some(base_name) = path.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let prefix = format!(".{base_name}.");
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with(&prefix) || !name_str.ends_with(".tmp") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let stale = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_none_or(|age| age >= max_age);
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn write_secret_file_atomic_raw(path: &Path, content: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    sweep_stale_secret_tmps(path, std::time::Duration::from_secs(60));
    let tmp_name = format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("secret"),
        Uuid::new_v4()
    );
    let tmp_path = parent.join(tmp_name);
    let mut guard = TempSecretFileGuard::new(tmp_path.clone());
    {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp_path)?;
        file.write_all(content)?;
        file.sync_all()?;
    }
    #[cfg(windows)]
    if let Some(username) = std::env::var("USERNAME")
        .ok()
        .filter(|name| !name.is_empty())
    {
        let principal = std::env::var("USERDOMAIN")
            .ok()
            .filter(|domain| !domain.is_empty())
            .map(|domain| format!("{domain}\\{username}"))
            .unwrap_or(username);
        match run_icacls_restrict(&tmp_path, &principal) {
            Ok(status) if status.success() => {}
            Ok(status) => {
                tracing::warn!(
                    path = %tmp_path.display(),
                    code = ?status.code(),
                    "icacls failed to restrict secret file ACL"
                );
            }
            Err(err) => {
                tracing::warn!(
                    path = %tmp_path.display(),
                    error = %err,
                    "failed to invoke icacls to restrict secret file ACL"
                );
            }
        }
    }
    let mut last_err = None;
    for attempt in 0..3u8 {
        match std::fs::rename(&tmp_path, path) {
            Ok(()) => {
                guard.defuse();
                return Ok(());
            }
            Err(err) => {
                last_err = Some(err);
                if attempt < 2 {
                    std::thread::sleep(std::time::Duration::from_millis(
                        15 * u64::from(attempt + 1),
                    ));
                }
            }
        }
    }
    Err(last_err
        .unwrap_or_else(|| std::io::Error::other("atomic rename failed"))
        .into())
}

fn save_vault_atomic(path: &Path, data: &VaultFile) -> Result<()> {
    let json = serde_json::to_vec_pretty(data)?;
    write_secret_file_atomic(path, &json)
}

fn build_summary(path: &Path, data: &VaultFile) -> SessionVaultSummary {
    let now = now_ms();
    let schools: Vec<SchoolSessionSummary> = data
        .schools
        .values()
        .map(|s| {
            let active_cookies: Vec<&SavedCookie> =
                s.cookies.iter().filter(|c| !c.is_expired(now)).collect();
            let has_ticket = if s.kind == "wrd" {
                active_cookies
                    .iter()
                    .any(|c| c.name.starts_with(TICKET_PREFIX) && !c.value.trim().is_empty())
            } else {
                !active_cookies.is_empty()
            };
            let state = if !has_ticket {
                "missing"
            } else if s.session_valid == Some(false) {
                "expired"
            } else if s.session_valid == Some(true) {
                "valid"
            } else {
                "loaded"
            };
            SchoolSessionSummary {
                school_id: s.school_id.clone(),
                display_name: s.display_name.clone(),
                kind: s.kind.clone(),
                base_url: s.base_url.clone(),
                host: s.host.clone(),
                cookie_count: active_cookies.len(),
                has_ticket,
                session_valid: s.session_valid,
                state: state.to_string(),
                updated_at_ms: s.updated_at_ms,
                last_verified_at_ms: s.last_verified_at_ms,
                last_message: s.last_message.clone(),
            }
        })
        .collect();

    let publishers: Vec<PublisherSessionSummary> = data
        .publishers
        .values()
        .map(|p| {
            let active_count = p.cookies.iter().filter(|c| !c.is_expired(now)).count();
            let state = if active_count == 0 {
                "missing"
            } else if p.session_valid == Some(false) {
                "expired"
            } else if p.session_valid == Some(true) {
                "valid"
            } else {
                "loaded"
            };
            PublisherSessionSummary {
                publisher: p.publisher.clone(),
                display_name: p.display_name.clone(),
                domains: p.domains.clone(),
                cookie_count: active_count,
                source: p.source.clone(),
                session_valid: p.session_valid,
                state: state.to_string(),
                updated_at_ms: p.updated_at_ms,
                last_verified_at_ms: p.last_verified_at_ms,
                last_message: p.last_message.clone(),
            }
        })
        .collect();

    let total_schools = schools.len();
    let total_publishers = publishers.len();
    SessionVaultSummary {
        vault_path: path.display().to_string(),
        schools,
        publishers,
        total_schools,
        total_publishers,
        updated_at_ms: data.updated_at_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_and_summary_never_leak_cookie_values() {
        let dir = tempfile::TempDir::new().unwrap();
        let vault = SessionVault::open(dir.path().join("session-vault.json")).unwrap();
        let secret_ticket = "super-secret-ticket-99887766";
        let secret_pub = "elsevier-session-bearer-abc123456";

        vault
            .upsert_school_cookies(
                "zju",
                "Zhejiang University",
                "wrd",
                "https://webvpn.zju.edu.cn",
                "webvpn.zju.edu.cn",
                vec![SavedCookie::simple(
                    "wengine_vpn_ticketwebvpn_zju_edu_cn",
                    secret_ticket,
                    Some(".webvpn.zju.edu.cn".into()),
                    Some("/".into()),
                )],
                Some(true),
                Some("ok"),
            )
            .unwrap();

        vault
            .upsert_publisher_cookies(
                "www.sciencedirect.com",
                "ScienceDirect",
                vec!["sciencedirect.com".into()],
                vec![
                    SavedCookie::simple(
                        "sd_session",
                        secret_pub,
                        Some(".sciencedirect.com".into()),
                        Some("/".into()),
                    ),
                    // Password-named fields must be stripped!
                    SavedCookie::simple(
                        "password",
                        "never-save-this",
                        Some(".sciencedirect.com".into()),
                        Some("/".into()),
                    ),
                ],
                "browser_unlock",
                Some(true),
                Some("unlocked once"),
            )
            .unwrap();

        let summary = vault.summary();
        let json = serde_json::to_string(&summary).unwrap();
        assert!(!json.contains(secret_ticket));
        assert!(!json.contains(secret_pub));
        assert!(!json.contains("never-save-this"));
        assert_eq!(summary.total_schools, 1);
        assert_eq!(summary.total_publishers, 1);
        assert_eq!(summary.publishers[0].cookie_count, 1);

        let dbg = format!("{:?}", vault);
        assert!(!dbg.contains(secret_ticket));
        assert!(!dbg.contains(secret_pub));

        let redacted = vault.redact_secrets(&format!("cookie={secret_ticket} pub={secret_pub}"));
        assert!(!redacted.contains(secret_ticket));
        assert!(!redacted.contains(secret_pub));
        assert!(redacted.contains("<redacted>"));
    }

    #[test]
    fn hot_reloads_on_external_change_and_populates_cookie_header() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("session-vault.json");
        let vault_a = SessionVault::open(&path).unwrap();
        let vault_b = SessionVault::open(&path).unwrap();

        vault_a
            .upsert_publisher_cookies(
                "onlinelibrary.wiley.com",
                "Wiley",
                vec!["onlinelibrary.wiley.com".into()],
                vec![SavedCookie::simple(
                    "JSESSIONID",
                    "wiley-token-123456",
                    Some(".onlinelibrary.wiley.com".into()),
                    Some("/".into()),
                )],
                "browser_unlock",
                Some(true),
                None,
            )
            .unwrap();

        assert!(vault_b.sync_if_changed());
        assert!(vault_b.has_valid_publisher_session("onlinelibrary.wiley.com"));
        let hdr = vault_b
            .cookie_header_for_url("https://onlinelibrary.wiley.com/doi/pdf/10.1002/test")
            .unwrap();
        assert_eq!(hdr, "JSESSIONID=wiley-token-123456");

        let jar = reqwest::cookie::Jar::default();
        vault_b.populate_cookie_jar(&jar);
        use reqwest::cookie::CookieStore;
        let jar_hdr = jar
            .cookies(&url::Url::parse("https://onlinelibrary.wiley.com/doi/10.1002/test").unwrap())
            .unwrap();
        assert!(jar_hdr
            .to_str()
            .unwrap()
            .contains("JSESSIONID=wiley-token-123456"));
    }

    #[test]
    fn vault_round_trips_legacy_plaintext_and_never_writes_secret_plaintext_on_windows() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("session-vault.json");
        let secret = "vault-secret-token-roundtrip-12345";

        let legacy = r#"{
            "schema": 1,
            "updated_at_ms": 1,
            "schools": {},
            "publishers": {
                "example.org": {
                    "publisher": "example.org",
                    "display_name": "Example",
                    "domains": ["example.org"],
                    "cookies": [{"name": "sid", "value": "legacy-secret", "path": "/"}],
                    "source": "legacy",
                    "updated_at_ms": 1
                }
            }
        }"#;
        std::fs::write(&path, legacy).unwrap();
        let vault = SessionVault::open(&path).unwrap();
        assert_eq!(
            vault
                .cookie_header_for_url("https://example.org/x")
                .as_deref(),
            Some("sid=legacy-secret")
        );

        vault
            .upsert_publisher_cookies(
                "example.org",
                "Example",
                vec!["example.org".into()],
                vec![SavedCookie::simple(
                    "sid",
                    secret,
                    Some(".example.org".into()),
                    Some("/".into()),
                )],
                "test",
                Some(true),
                None,
            )
            .unwrap();
        #[cfg(windows)]
        {
            let raw = std::fs::read_to_string(&path).unwrap();
            assert!(raw.contains("\"encrypted\": true"));
            assert!(!raw.contains(secret));
        }
        let reopened = SessionVault::open(&path).unwrap();
        assert_eq!(
            reopened
                .cookie_header_for_url("https://example.org/x")
                .as_deref(),
            Some(format!("sid={secret}").as_str())
        );
    }

    #[cfg(windows)]
    #[test]
    fn write_secret_file_atomic_does_not_leak_icacls_stdout() {
        const CHILD_ENV: &str = "PF_TEST_ICACLS_CHILD_DIR";
        if let Ok(dir) = std::env::var(CHILD_ENV) {
            let target = PathBuf::from(dir).join("secret.json");
            write_secret_file_atomic(&target, br#"{"ok":true}"#).unwrap();
            return;
        }
        let dir = tempfile::TempDir::new().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "session_vault::tests::write_secret_file_atomic_does_not_leak_icacls_stdout",
                "--nocapture",
            ])
            .env(CHILD_ENV, dir.path())
            .output()
            .expect("spawn child test");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "child test failed: stdout={stdout}\nstderr={stderr}"
        );
        assert!(
            !stdout.contains("processed file:") && !stdout.contains("Successfully processed"),
            "icacls leaked to stdout: {stdout}"
        );
        assert!(
            !stderr.contains("processed file:") && !stderr.contains("Successfully processed"),
            "icacls leaked to stderr: {stderr}"
        );
    }
}
