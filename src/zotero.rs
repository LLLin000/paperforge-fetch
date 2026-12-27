//! Zotero Local writer supporting Zotero 6, 7, 8, and 10+ with 3-tier fallback:
//!
//! - **Tier 1**: Zotero 10+ Local REST API (`http://127.0.0.1:23119/api/users/0/items`)
//!   with `Zotero-Server-ID` and `Zotero-API-Key` (granted via `POST /api/local/authorize`).
//! - **Tier 2**: Built-in Zotero Connector Local HTTP protocol
//!   (`http://127.0.0.1:23119/connector/*`) — works on Zotero 6, 7, 8, AND 10
//!   with zero plugins and zero API key required.
//! - **Tier 3**: Graceful local staging fallback when Zotero desktop is not
//!   running — preserves the verified artifact in `output_dir` and reports
//!   `zotero_status: "staged_locally"`.
//!
//! Docs:
//! - https://www.zotero.org/support/dev/web_api/v3/local_api
//! - https://www.zotero.org/support/dev/web_api/v3/write_requests
//! - https://www.zotero.org/support/dev/web_api/v3/file_upload

use crate::domain::PaperRef;
use crate::error::{FetchError, Result};
use crate::format_adapter::CanonicalFulltext;
use std::path::Path;
use std::sync::Mutex;

const CONNECTOR_API_VERSION: &str = "2";

/// Result of attempting to write a verified paper into Zotero.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct ZoteroWriteOutcome {
    /// One of `"attached_api"`, `"attached_connector"`, or `"staged_locally"`.
    pub zotero_status: String,
    /// Created Zotero item key (Tier 1) or connector item ID (Tier 2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zotero_key: Option<String>,
    /// Resolved collection key (Tier 1) or matched collection target name/ID (Tier 2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zotero_collection: Option<String>,
    /// Optional human-readable diagnostic message (e.g. fallback or offline staging note).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// A collection target returned by `POST /connector/getSelectedCollection`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct ConnectorCollectionTarget {
    pub id: serde_json::Value,
    pub name: String,
    #[serde(default)]
    pub level: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

/// A created/updated Zotero item.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct ZoteroItem {
    pub key: String,
    pub version: Option<i64>,
}

/// A Zotero collection returned by `GET /users/0/collections`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct ZoteroCollection {
    pub key: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_key: Option<String>,
}

/// True when `s` matches Zotero's canonical 8-character uppercase alphanumeric key format.
pub fn looks_like_zotero_key(s: &str) -> bool {
    s.len() == 8
        && s.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// Client for the Zotero Local API (v10+) and Zotero Connector HTTP server (v6/7/8/10+).
///
/// `new` normalizes the REST base URL to `<origin>/api` and derives the
/// Connector base URL as `<origin>/connector`.
pub struct ZoteroClient {
    origin: String,
    base: String,
    server_id: Mutex<Option<String>>,
    api_key: Mutex<Option<String>>,
    http: reqwest::Client,
}

impl ZoteroClient {
    pub fn new(base_url: &str) -> Result<Self> {
        let parsed = url::Url::parse(base_url)?;
        let origin = format!("{}://{}", parsed.scheme(), parsed.authority());
        // Last non-empty path segment, or "api" when the URL has no path.
        let seg = parsed
            .path()
            .split('/')
            .rfind(|c| !c.is_empty())
            .unwrap_or("api");
        let base = format!("{origin}/{seg}");
        let mut builder = reqwest::Client::builder();
        if matches!(
            parsed.host_str(),
            Some("127.0.0.1" | "localhost" | "::1" | "[::1]")
        ) {
            builder = builder.no_proxy();
        }
        let http = builder.build()?;
        Ok(Self {
            origin,
            base,
            server_id: Mutex::new(None),
            api_key: Mutex::new(None),
            http,
        })
    }

    /// Normalized REST base URL, e.g. `http://localhost:23119/api`.
    pub fn base_url(&self) -> &str {
        &self.base
    }

    /// Built-in Zotero Connector base URL, e.g. `http://localhost:23119/connector`.
    pub fn connector_base_url(&self) -> String {
        format!("{}/connector", self.origin)
    }

    pub fn server_id(&self) -> Option<String> {
        self.server_id.lock().unwrap().clone()
    }

    /// Current local API key, if one has been granted or configured.
    pub fn api_key(&self) -> Option<String> {
        self.api_key.lock().unwrap().clone()
    }

    /// Overwrite the local API key (e.g. a persisted key from a `remember=true` grant).
    pub fn set_api_key(&self, key: Option<String>) {
        *self.api_key.lock().unwrap() = key;
    }

    /// `GET <base>/` and read the `Zotero-Server-ID` header; stored and returned.
    /// On Zotero < 10 the header is absent — the client keeps an empty ID and
    /// warns, since writes will 428/401 anyway.
    pub async fn probe(&self) -> Result<String> {
        let resp = self.http.get(format!("{}/", self.base)).send().await?;
        if !resp.status().is_success() {
            return Err(zotero_http_error(resp).await);
        }
        let id = resp
            .headers()
            .get("Zotero-Server-ID")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        if id.is_empty() {
            tracing::warn!(
                "zotero: response has no Zotero-Server-ID header (Zotero < 10?); writes need Zotero 10+"
            );
        }
        *self.server_id.lock().unwrap() = Some(id.clone());
        Ok(id)
    }

    /// `POST <base>/local/authorize` with `{"appName": app_name}`. Zotero shows the
    /// user a grant dialog; the 32-char key from the response is stored for writes.
    /// Handles 403 (denied) and 429 (dialog limit, honours `Retry-After`, one retry).
    pub async fn authorize(&self, app_name: &str) -> Result<String> {
        let body = serde_json::json!({ "appName": app_name }).to_string();
        let mut resp = self
            .write("POST", "local/authorize", &body, "application/json")
            .await?;
        if resp.status().as_u16() == 429 {
            let wait = resp
                .headers()
                .get("Retry-After")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(11);
            tracing::warn!("zotero: 429 on authorize (dialog spam limit); retrying in {wait}s");
            tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
            resp = self
                .write("POST", "local/authorize", &body, "application/json")
                .await?;
        }
        if !resp.status().is_success() {
            return Err(zotero_http_error(resp).await);
        }
        let out: serde_json::Value = resp.json().await.map_err(FetchError::Http)?;
        let key = out["key"]
            .as_str()
            .ok_or_else(|| FetchError::Zotero("authorize: no `key` in response".into()))?
            .to_string();
        self.set_api_key(Some(key.clone()));
        Ok(key)
    }

    /// Create a `journalArticle` item from `paper` (with optional collection) via
    /// `POST <base>/users/0/items`; returns the new item key.
    pub async fn create_item(
        &self,
        paper: &PaperRef,
        collection_key: Option<&str>,
    ) -> Result<String> {
        self.create_item_with_canonical(paper, None, collection_key)
            .await
    }

    /// List collections in the local user library (`GET <base>/users/0/collections`).
    /// Per the Zotero Local API spec, reads require no API key or Server-ID.
    pub async fn list_collections(&self) -> Result<Vec<ZoteroCollection>> {
        let resp = self
            .http
            .get(format!("{}/users/0/collections", self.base))
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(zotero_http_error(resp).await);
        }
        let raw: serde_json::Value = resp.json().await.map_err(FetchError::Http)?;
        Ok(parse_collections_json(&raw))
    }

    /// Create a new top-level collection (`POST <base>/users/0/collections`)
    /// with `[{"name": name}]` and return the created collection key.
    pub async fn create_collection(&self, name: &str) -> Result<String> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(FetchError::InvalidInput(
                "zotero collection name must not be empty".into(),
            ));
        }
        let body = serde_json::json!([{ "name": trimmed }]).to_string();
        let resp = self
            .write("POST", "users/0/collections", &body, "application/json")
            .await?;
        if !resp.status().is_success() {
            return Err(zotero_http_error(resp).await);
        }
        let out: serde_json::Value = resp.json().await.map_err(FetchError::Http)?;
        parse_created_key(&out, "create_collection")
    }

    /// Read-only lookup of a collection key or display name in `GET /users/0/collections`.
    /// Returns `Ok(Some(key))` on match (or key-like fallback), `Ok(None)` when absent.
    pub async fn find_collection_key(&self, key_or_name: &str) -> Result<Option<String>> {
        let trimmed = key_or_name.trim();
        if trimmed.is_empty() {
            return Err(FetchError::InvalidInput(
                "zotero collection must not be empty".into(),
            ));
        }
        let key_like = looks_like_zotero_key(trimmed);
        let collections = match self.list_collections().await {
            Ok(cols) => cols,
            Err(err) => {
                if key_like {
                    tracing::warn!(
                        %err,
                        collection = trimmed,
                        "zotero: could not list collections; using key-like identifier directly"
                    );
                    return Ok(Some(trimmed.to_string()));
                }
                return Err(err);
            }
        };
        if let Some(c) = collections
            .iter()
            .find(|c| c.key.eq_ignore_ascii_case(trimmed))
        {
            return Ok(Some(c.key.clone()));
        }
        if let Some(c) = collections.iter().find(|c| c.name.trim() == trimmed) {
            return Ok(Some(c.key.clone()));
        }
        let lower = trimmed.to_ascii_lowercase();
        if let Some(c) = collections
            .iter()
            .find(|c| c.name.trim().to_ascii_lowercase() == lower)
        {
            return Ok(Some(c.key.clone()));
        }
        if key_like {
            return Ok(Some(trimmed.to_string()));
        }
        Ok(None)
    }

    /// Resolve a user-supplied collection key or display name (e.g. `"pf-inbox"`,
    /// `"宫颈癌"`, or `"ABCD1234"`) to its canonical Zotero collection key.
    ///
    /// Matches exact key (case-insensitive) first, then exact name, then
    /// case-insensitive name. If a named collection does not yet exist in
    /// `GET /users/0/collections`, automatically creates it via
    /// `POST /users/0/collections` (`[{"name": collection_name}]`) and returns
    /// the newly created key.
    pub async fn resolve_collection_key(&self, key_or_name: &str) -> Result<String> {
        let trimmed = key_or_name.trim();
        if let Some(key) = self.find_collection_key(trimmed).await? {
            return Ok(key);
        }
        match self.create_collection(trimmed).await {
            Ok(new_key) => {
                tracing::info!(
                    collection = trimmed,
                    key = %new_key,
                    "zotero: auto-created missing collection"
                );
                Ok(new_key)
            }
            Err(err) if is_api_fallback_error(&err) => Err(err),
            Err(err) => {
                tracing::warn!(
                    %err,
                    collection = trimmed,
                    "zotero: collection not found and auto-create failed"
                );
                Err(FetchError::Zotero(format!(
                    "collection not found: {trimmed} (auto-create failed: {err})"
                )))
            }
        }
    }

    /// Create a `journalArticle` item enriched strictly from confident structured
    /// `CanonicalFulltext` fields (when available) + optional collection.
    pub async fn create_item_with_canonical(
        &self,
        paper: &PaperRef,
        canonical: Option<&CanonicalFulltext>,
        collection_key: Option<&str>,
    ) -> Result<String> {
        let mut item = journal_article_payload_from_canonical(paper, canonical);
        if let Some(c) = collection_key.map(str::trim).filter(|c| !c.is_empty()) {
            item["collections"] = serde_json::json!([c]);
        }
        let body = serde_json::json!([item]).to_string();
        let resp = self
            .write("POST", "users/0/items", &body, "application/json")
            .await?;
        if !resp.status().is_success() {
            return Err(zotero_http_error(resp).await);
        }
        let out: serde_json::Value = resp.json().await.map_err(FetchError::Http)?;
        parse_created_key(&out, "create_item")
    }

    /// Create a child attachment item and run the 3-phase file upload;
    /// returns the attachment key. Infers MIME `contentType` from extension
    /// (`.pdf`, `.html`/`.htm`, `.xml`, `.md`).
    pub async fn upload_attachment(
        &self,
        parent_key: &str,
        file_path: &Path,
        title: Option<&str>,
    ) -> Result<String> {
        let key = self
            .create_attachment_item(parent_key, file_path, title)
            .await?;
        self.upload_file_to_attachment(&key, file_path).await?;
        Ok(key)
    }

    /// Parent item + child PDF attachment + optional collection. Returns the
    /// parent key.
    pub async fn attach_pdf(
        &self,
        paper: &PaperRef,
        pdf_path: &Path,
        collection_key: Option<&str>,
    ) -> Result<String> {
        self.attach_artifact(paper, pdf_path, collection_key).await
    }

    /// Parent item + child attachment in its original verified format (`.pdf`,
    /// `.html`, `.xml`, `.md`) + optional collection. Returns the parent key.
    pub async fn attach_artifact(
        &self,
        paper: &PaperRef,
        artifact_path: &Path,
        collection_key: Option<&str>,
    ) -> Result<String> {
        self.attach_artifact_with_canonical(paper, artifact_path, None, collection_key)
            .await
    }

    /// Parent item (enriched from confident structured `CanonicalFulltext` when
    /// provided) + child attachment in its original verified format + optional
    /// collection. Returns the parent key.
    pub async fn attach_artifact_with_canonical(
        &self,
        paper: &PaperRef,
        artifact_path: &Path,
        canonical: Option<&CanonicalFulltext>,
        collection_key: Option<&str>,
    ) -> Result<String> {
        let parent = self
            .create_item_with_canonical(paper, canonical, collection_key)
            .await?;
        let label = attachment_format_label(artifact_path);
        let title_base = paper
            .title
            .as_deref()
            .filter(|t| !t.trim().is_empty())
            .or_else(|| {
                canonical
                    .map(|c| c.title.as_str())
                    .filter(|t| !t.trim().is_empty() && *t != "Untitled Research Article")
            });
        let title = title_base.map(|t| format!("{t} ({label})"));
        self.upload_attachment(&parent, artifact_path, title.as_deref())
            .await?;
        Ok(parent)
    }

    // ── Tier 2: Zotero 6/7/8/10 built-in Connector Local HTTP protocol ───

    /// `POST <origin>/connector/ping` with `{}`. Returns `Ok(true)` when Zotero
    /// desktop is running and exposes the Connector HTTP endpoint.
    pub async fn connector_ping(&self) -> Result<bool> {
        let resp = self
            .http
            .post(format!("{}/connector/ping", self.origin))
            .header("Content-Type", "application/json")
            .header("X-Zotero-Connector-API-Version", CONNECTOR_API_VERSION)
            .timeout(std::time::Duration::from_secs(2))
            .body("{}")
            .send()
            .await?;
        Ok(resp.status().is_success())
    }

    /// `POST <origin>/connector/getSelectedCollection` with `{}`. Lists the
    /// user's collections/targets exposed by the running Zotero desktop app.
    pub async fn connector_get_selected_collection(
        &self,
    ) -> Result<Vec<ConnectorCollectionTarget>> {
        let resp = self
            .http
            .post(format!("{}/connector/getSelectedCollection", self.origin))
            .header("Content-Type", "application/json")
            .header("X-Zotero-Connector-API-Version", CONNECTOR_API_VERSION)
            .timeout(std::time::Duration::from_secs(5))
            .body("{}")
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(zotero_http_error(resp).await);
        }
        let raw: serde_json::Value = resp.json().await.map_err(FetchError::Http)?;
        Ok(parse_connector_targets_json(&raw))
    }

    /// `POST <origin>/connector/saveItems` creating a bibliographic item in the
    /// active connector session.
    pub async fn connector_save_items(
        &self,
        session_id: &str,
        uri: &str,
        item: &serde_json::Value,
    ) -> Result<()> {
        let body = serde_json::json!({
            "sessionID": session_id,
            "uri": uri,
            "items": [item],
        })
        .to_string();
        let resp = self
            .http
            .post(format!("{}/connector/saveItems", self.origin))
            .header("Content-Type", "application/json")
            .header("X-Zotero-Connector-API-Version", CONNECTOR_API_VERSION)
            .body(body)
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(zotero_http_error(resp).await);
        }
        Ok(())
    }

    /// `POST <origin>/connector/updateSession` routing items in `session_id` to
    /// the given collection target ID returned by `getSelectedCollection`.
    pub async fn connector_update_session(
        &self,
        session_id: &str,
        target: &serde_json::Value,
    ) -> Result<()> {
        let body = serde_json::json!({
            "sessionID": session_id,
            "target": target,
            "tags": [],
        })
        .to_string();
        let resp = self
            .http
            .post(format!("{}/connector/updateSession", self.origin))
            .header("Content-Type", "application/json")
            .header("X-Zotero-Connector-API-Version", CONNECTOR_API_VERSION)
            .body(body)
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(zotero_http_error(resp).await);
        }
        Ok(())
    }

    /// `POST <origin>/connector/saveAttachment` streaming raw artifact bytes
    /// with `X-Zotero-Connector-API-Version: 2` and ASCII-safe `X-Metadata`.
    pub async fn connector_save_attachment(
        &self,
        session_id: &str,
        parent_item_id: &str,
        file_path: &Path,
        title: Option<&str>,
        url: Option<&str>,
    ) -> Result<()> {
        let filename = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("paper.pdf");
        let content_type = infer_attachment_content_type(filename);
        let meta = serde_json::json!({
            "sessionID": session_id,
            "parentItemID": parent_item_id,
            "title": title.unwrap_or(filename),
            "url": url.unwrap_or(""),
        });
        let meta_header = json_ascii_escape(&meta.to_string());
        let bytes = tokio::fs::read(file_path).await?;
        let resp = self
            .http
            .post(format!("{}/connector/saveAttachment", self.origin))
            .header("Content-Type", content_type)
            .header("X-Zotero-Connector-API-Version", CONNECTOR_API_VERSION)
            .header("X-Metadata", meta_header)
            .body(bytes)
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(zotero_http_error(resp).await);
        }
        Ok(())
    }

    /// Attach a verified paper & artifact via the built-in Zotero Connector
    /// HTTP protocol (`ping` → `saveItems` → optional `updateSession` →
    /// `saveAttachment`). If Zotero is unreachable, returns Tier 3
    /// `staged_locally` without deleting or modifying `artifact_path`.
    pub async fn attach_via_connector(
        &self,
        paper: &PaperRef,
        artifact_path: &Path,
        canonical: Option<&CanonicalFulltext>,
        collection: Option<&str>,
    ) -> Result<ZoteroWriteOutcome> {
        let requested_col = collection
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(ToString::to_string);
        match self.connector_ping().await {
            Ok(true) => {}
            Ok(false) => {
                return Ok(staged_locally_outcome(
                    artifact_path,
                    requested_col,
                    "Zotero Connector ping returned non-2xx",
                ));
            }
            Err(err) => {
                return Ok(staged_locally_outcome(
                    artifact_path,
                    requested_col,
                    &format!("Zotero desktop is not running ({err})"),
                ));
            }
        }

        let session_id = format!("pf-{}", uuid::Uuid::new_v4().simple());
        let item_id = format!("item-{}", uuid::Uuid::new_v4().simple());
        let item = connector_item_payload(paper, canonical, &item_id);
        let uri = item
            .get("url")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("https://paperforge.local")
            .to_string();

        self.connector_save_items(&session_id, &uri, &item).await?;

        let mut matched_collection: Option<String> = None;
        let mut collection_note: Option<String> = None;
        if let Some(col_query) = requested_col.as_deref() {
            match self.connector_get_selected_collection().await {
                Ok(targets) => {
                    if let Some(target) = match_connector_target(&targets, col_query) {
                        self.connector_update_session(&session_id, &target.id)
                            .await?;
                        matched_collection = Some(if target.name.trim().is_empty() {
                            col_query.to_string()
                        } else {
                            target.name.clone()
                        });
                    } else {
                        tracing::warn!(
                            collection = col_query,
                            "zotero connector: requested collection not found in targets; falling back to currently selected collection"
                        );
                        collection_note = Some(format!(
                            "attached via Zotero Connector: target collection '{col_query}' was not found in Zotero's connector tree; fell back to currently selected Zotero collection"
                        ));
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        %err,
                        collection = col_query,
                        "zotero connector: getSelectedCollection failed; falling back to currently selected collection"
                    );
                    collection_note = Some(format!(
                        "attached via Zotero Connector: could not query collections for '{col_query}' ({err}); fell back to currently selected Zotero collection"
                    ));
                }
            }
        }

        let label = attachment_format_label(artifact_path);
        let title_base = paper
            .title
            .as_deref()
            .filter(|t| !t.trim().is_empty())
            .or_else(|| {
                canonical
                    .map(|c| c.title.as_str())
                    .filter(|t| !t.trim().is_empty() && *t != "Untitled Research Article")
            });
        let title = title_base.map(|t| format!("{t} ({label})"));
        self.connector_save_attachment(
            &session_id,
            &item_id,
            artifact_path,
            title.as_deref(),
            Some(&uri),
        )
        .await?;

        Ok(ZoteroWriteOutcome {
            zotero_status: "attached_connector".to_string(),
            zotero_key: Some(item_id),
            zotero_collection: matched_collection,
            message: collection_note.or_else(|| Some("attached via Zotero Connector".to_string())),
        })
    }

    /// 3-Tier universal Zotero writeback:
    /// 1. Zotero 10+ Local REST API (`/api/users/0/items`) when supported;
    /// 2. Built-in Zotero Connector HTTP (`/connector/*`) on 404/405/403 or
    ///    missing `Zotero-Server-ID` (Zotero 6/7/8);
    /// 3. Local staging (`zotero_status: "staged_locally"`) when Zotero is closed.
    pub async fn attach_with_fallback(
        &self,
        paper: &PaperRef,
        artifact_path: &Path,
        canonical: Option<&CanonicalFulltext>,
        collection: Option<&str>,
    ) -> Result<ZoteroWriteOutcome> {
        let requested_col = collection
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(ToString::to_string);

        // Tier 1 probe + optional authorize + collection resolve + attach.
        let server_id = match self.probe().await {
            Ok(id) => id,
            Err(err) if is_api_fallback_error(&err) || is_connect_or_timeout_error(&err) => {
                tracing::debug!(%err, "zotero REST probe unavailable; falling back to Connector/local staging");
                return self
                    .attach_via_connector(paper, artifact_path, canonical, collection)
                    .await;
            }
            Err(err) => return Err(err),
        };
        if server_id.is_empty() {
            return self
                .attach_via_connector(paper, artifact_path, canonical, collection)
                .await;
        }
        if self.api_key().is_none() {
            if let Err(err) = self.authorize("PaperForge-fetch").await {
                if is_api_fallback_error(&err) || is_connect_or_timeout_error(&err) {
                    tracing::debug!(%err, "zotero REST authorize unavailable; falling back to Connector");
                    return self
                        .attach_via_connector(paper, artifact_path, canonical, collection)
                        .await;
                }
                return Err(err);
            }
        }
        let mut col_warning: Option<String> = None;
        let resolved_col = match requested_col.as_deref() {
            Some(col) => match self.resolve_collection_key(col).await {
                Ok(key) => Some(key),
                Err(err) if is_api_fallback_error(&err) || is_connect_or_timeout_error(&err) => {
                    return self
                        .attach_via_connector(paper, artifact_path, canonical, collection)
                        .await;
                }
                Err(err) => {
                    tracing::warn!(
                        %err,
                        collection = col,
                        "zotero REST: could not resolve or auto-create collection; saving to library root"
                    );
                    col_warning = Some(format!(
                        "collection '{col}' could not be resolved or auto-created ({err}); saved to Zotero library root"
                    ));
                    None
                }
            },
            None => None,
        };
        match self
            .attach_artifact_with_canonical(
                paper,
                artifact_path,
                canonical,
                resolved_col.as_deref(),
            )
            .await
        {
            Ok(key) => Ok(ZoteroWriteOutcome {
                zotero_status: "attached_api".to_string(),
                zotero_key: Some(key),
                zotero_collection: resolved_col,
                message: col_warning,
            }),
            Err(err) if is_api_fallback_error(&err) => {
                tracing::info!(
                    %err,
                    "zotero REST write rejected/unsupported; falling back to Zotero Connector"
                );
                self.attach_via_connector(paper, artifact_path, canonical, collection)
                    .await
            }
            Err(err) if is_connect_or_timeout_error(&err) => Ok(staged_locally_outcome(
                artifact_path,
                requested_col,
                &format!("Zotero desktop disconnected ({err})"),
            )),
            Err(err) => Err(err),
        }
    }

    /// Add `item_key` to `collection_key`: `GET` the item for its version, then
    /// `PATCH /users/0/items/{key}` with `{"collections":[key]}` and
    /// `If-Unmodified-Since-Version`. Retries once on 412 with a fresh version.
    pub async fn add_to_collection(&self, item_key: &str, collection_key: &str) -> Result<()> {
        for attempt in 0..2 {
            let resp = self
                .http()
                .get(format!("{}/users/0/items/{item_key}", self.base))
                .send()
                .await?;
            if !resp.status().is_success() {
                return Err(zotero_http_error(resp).await);
            }
            let v: serde_json::Value = resp.json().await.map_err(FetchError::Http)?;
            let version = v["version"]
                .as_i64()
                .or_else(|| v["data"]["version"].as_i64());
            let body = serde_json::json!({ "collections": [collection_key] }).to_string();
            let resp = self
                .write_with_precondition(
                    "PATCH",
                    &format!("users/0/items/{item_key}"),
                    &body,
                    "application/json",
                    version,
                )
                .await?;
            let status = resp.status();
            if status.is_success() {
                return Ok(());
            }
            if status.as_u16() == 412 && attempt == 0 {
                tracing::warn!("zotero: 412 on collection patch; re-reading item version");
                continue;
            }
            return Err(zotero_http_error(resp).await);
        }
        unreachable!()
    }

    // ── internals ────────────────────────────────────────────────────────

    async fn create_attachment_item(
        &self,
        parent_key: &str,
        pdf_path: &Path,
        title: Option<&str>,
    ) -> Result<String> {
        let filename = pdf_path
            .file_name()
            .and_then(|n| n.to_str())
            .map(String::from)
            .unwrap_or_else(|| "paper.pdf".into());
        let body =
            serde_json::json!([attachment_item_payload(parent_key, &filename, title)]).to_string();
        let resp = self
            .write("POST", "users/0/items", &body, "application/json")
            .await?;
        if !resp.status().is_success() {
            return Err(zotero_http_error(resp).await);
        }
        let out: serde_json::Value = resp.json().await.map_err(FetchError::Http)?;
        parse_created_key(&out, "attachment_item")
    }

    /// 3-phase file upload (full upload; binary diffs are not supported locally).
    async fn upload_file_to_attachment(&self, item_key: &str, pdf_path: &Path) -> Result<()> {
        let meta = compute_file_meta(pdf_path)?;

        // Step 1: authorization — form params + If-None-Match: *
        let form_body = upload_form_params(&meta, pdf_path);
        let resp = self
            .write_with_precondition(
                "POST",
                &format!("users/0/items/{item_key}/file"),
                &form_body,
                "application/x-www-form-urlencoded",
                None,
            )
            .await?;
        if !resp.status().is_success() {
            return Err(zotero_http_error(resp).await);
        }
        let auth: serde_json::Value = resp.json().await.map_err(FetchError::Http)?;
        if auth.get("exists").is_some() {
            // File already in Zotero storage and associated with this item.
            return Ok(());
        }
        let upload_url = auth
            .get("url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| FetchError::Zotero("upload auth: no `url` in response".into()))?
            .to_string();
        let upload_key = auth
            .get("uploadKey")
            .and_then(|v| v.as_str())
            .ok_or_else(|| FetchError::Zotero("upload auth: no `uploadKey` in response".into()))?
            .to_string();
        // Locally the url is relative to the server (e.g. /api/local/uploads/<key>).
        let upload_url = if upload_url.starts_with("http") {
            upload_url
        } else {
            format!(
                "{}/{}",
                url::Url::parse(&self.base)
                    .map(|u| {
                        format!(
                            "{}://{}",
                            if u.scheme() == "https" {
                                "https"
                            } else {
                                "http"
                            },
                            u.authority()
                        )
                    })
                    .unwrap_or_else(|_| "http://localhost:23119".to_string()),
                upload_url.trim_start_matches('/')
            )
        };
        let fallback_ct = infer_attachment_content_type(
            pdf_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("paper.pdf"),
        );
        let content_type = auth
            .get("contentType")
            .and_then(|v| v.as_str())
            .unwrap_or(fallback_ct);

        // Step 2: POST the bytes. Authorized by the upload key alone — no API
        // key, no Zotero-Server-ID (docs), so send neither.
        let bytes = tokio::fs::read(pdf_path).await?;
        let resp = self
            .http()
            .post(&upload_url)
            .header("Content-Type", content_type)
            .body(bytes)
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(zotero_http_error(resp).await);
        }

        // Step 3: register the upload (If-None-Match: *).
        let body = format!("upload={}", form(&upload_key));
        let resp = self
            .write_with_precondition(
                "POST",
                &format!("users/0/items/{item_key}/file"),
                &body,
                "application/x-www-form-urlencoded",
                None,
            )
            .await?;
        if !resp.status().is_success() {
            return Err(zotero_http_error(resp).await);
        }
        Ok(())
    }

    /// Write with `Zotero-Server-ID` + `Zotero-API-Key` headers, optional
    /// `If-Unmodified-Since-Version`, and always an `If-None-Match: *` or
    /// `If-Match` precondition where one is required: file-endpoint writes use
    /// `If-None-Match: *` for new uploads (the docs' 228/412 rule).
    async fn write(
        &self,
        method: &str,
        rel_path: &str,
        body: &str,
        content_type: &str,
    ) -> Result<reqwest::Response> {
        self.write_with_precondition(method, rel_path, body, content_type, None)
            .await
    }

    async fn write_with_precondition(
        &self,
        method: &str,
        rel_path: &str,
        body: &str,
        content_type: &str,
        version: Option<i64>,
    ) -> Result<reqwest::Response> {
        let url = format!("{}/{}", self.base, rel_path);
        let req = match method {
            "POST" => self.http().post(&url),
            "PATCH" => self.http().patch(&url),
            "PUT" => self.http().put(&url),
            "DELETE" => self.http().delete(&url),
            "GET" => self.http().get(&url),
            _ => return Err(FetchError::Zotero(format!("unsupported method {method}"))),
        };
        // Every write sends Zotero-Server-ID (428 without it). The
        // file-endpoint writes need If-None-Match: * (new uploads) or
        // If-Match <md5> (existing files); bare item writes need neither.
        let mut req = req
            .header("Content-Type", content_type)
            .body(body.to_string());
        if let Some(id) = self.server_id().filter(|id| !id.is_empty()) {
            req = req.header("Zotero-Server-ID", id);
        }
        if let Some(k) = self.api_key.lock().unwrap().clone() {
            req = req.header("Zotero-API-Key", &k);
        }
        if let Some(v) = version {
            req = req.header("If-Unmodified-Since-Version", v.to_string());
        }
        if rel_path.contains("/file") {
            req = req.header("If-None-Match", "*");
        }
        Ok(req.send().await?)
    }

    /// Shared HTTP client (public for tests / byte-upload reuse).
    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }
}

// ── pure payload / helper builders ─────────────────────────────────────────

/// Editable JSON for a new `journalArticle`. Title falls back to DOI, then the
/// paper key. Identifiers without first-class fields go into `extra` (a
/// validated free-text field); no invented fields.
pub fn journal_article_payload(paper: &PaperRef) -> serde_json::Value {
    journal_article_payload_from_canonical(paper, None)
}

/// Editable JSON for a new `journalArticle`, optionally enriched strictly from
/// confident structured fields on [`CanonicalFulltext`] (JATS `<front>` or
/// structured HTML JSON-LD / Highwire `<meta>`). When metadata is sparse, emits
/// only verified essentials (`itemType`, `title`, uppercase `DOI`, `url`, `extra`).
pub fn journal_article_payload_from_canonical(
    paper: &PaperRef,
    canonical: Option<&CanonicalFulltext>,
) -> serde_json::Value {
    let doi = paper
        .doi
        .clone()
        .filter(|d| !d.trim().is_empty())
        .or_else(|| {
            canonical
                .and_then(|c| c.doi.clone())
                .filter(|d| !d.trim().is_empty())
        });
    let pmid = paper
        .pmid
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            canonical
                .and_then(|c| c.pmid.clone())
                .filter(|s| !s.trim().is_empty())
        });
    let pmcid = paper
        .pmcid
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            canonical
                .and_then(|c| c.pmcid.clone())
                .filter(|s| !s.trim().is_empty())
        });
    let arxiv_id = paper
        .arxiv_id
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            canonical
                .and_then(|c| c.arxiv_id.clone())
                .filter(|s| !s.trim().is_empty())
        });

    let title = paper
        .title
        .clone()
        .filter(|t| !t.trim().is_empty())
        .or_else(|| {
            canonical
                .map(|c| c.title.clone())
                .filter(|t| !t.trim().is_empty() && t != "Untitled Research Article")
        })
        .or_else(|| doi.clone())
        .unwrap_or_else(|| paper.key());

    let mut extra: Vec<String> = Vec::new();
    if let Some(pmid) = &pmid {
        extra.push(format!("PMID: {pmid}"));
    }
    if let Some(pmcid) = &pmcid {
        extra.push(format!("PMCID: {pmcid}"));
    }
    if let Some(arxiv) = &arxiv_id {
        extra.push(format!("arXiv: {arxiv}"));
    }
    if let Some(input) = &paper.input {
        extra.push(format!("Source: {input}"));
    }
    let url = doi
        .as_ref()
        .map(|d| format!("https://doi.org/{d}"))
        .or_else(|| {
            pmid.as_ref()
                .map(|p| format!("https://pubmed.ncbi.nlm.nih.gov/{p}"))
        })
        .or_else(|| {
            arxiv_id
                .as_ref()
                .map(|a| format!("https://arxiv.org/abs/{a}"))
        });
    let mut obj = serde_json::json!({
        "itemType": "journalArticle",
        "title": title,
    });
    if let Some(y) = paper.year.or_else(|| canonical.and_then(|c| c.year)) {
        obj["date"] = serde_json::json!(y.to_string());
    }
    if let Some(doi) = &doi {
        obj["DOI"] = serde_json::json!(doi);
    }
    if let Some(u) = url {
        obj["url"] = serde_json::json!(u);
    }
    if let Some(c) = canonical {
        if !c.authors.is_empty() {
            let creators: Vec<serde_json::Value> = c
                .authors
                .iter()
                .filter(|a| !a.name.trim().is_empty())
                .map(|a| zotero_creator_json(&a.name))
                .collect();
            if !creators.is_empty() {
                obj["creators"] = serde_json::Value::Array(creators);
            }
        }
        if let Some(journal) = c
            .journal
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            obj["publicationTitle"] = serde_json::json!(journal);
        }
        if let Some(abs) = c
            .abstract_text
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            obj["abstractNote"] = serde_json::json!(abs);
        }
    }
    if !extra.is_empty() {
        obj["extra"] = serde_json::json!(extra.join("\n"));
    }
    obj
}

fn zotero_creator_json(raw_name: &str) -> serde_json::Value {
    let clean = raw_name.trim();
    if let Some((last, first)) = clean.split_once(',') {
        let last = last.trim();
        let first = first.trim();
        if !last.is_empty() && !first.is_empty() {
            return serde_json::json!({
                "creatorType": "author",
                "firstName": first,
                "lastName": last,
            });
        }
    }
    let parts: Vec<&str> = clean.split_whitespace().collect();
    if parts.len() >= 2 {
        let last = parts[parts.len() - 1];
        let first = parts[..parts.len() - 1].join(" ");
        serde_json::json!({
            "creatorType": "author",
            "firstName": first,
            "lastName": last,
        })
    } else {
        serde_json::json!({
            "creatorType": "author",
            "name": clean,
        })
    }
}

/// Infer Zotero attachment MIME `contentType` from filename/path extension.
/// Defaults to `application/pdf` when no recognized extension is present so
/// legacy callers remain 100% compatible.
pub fn infer_attachment_content_type(filename_or_path: &str) -> &'static str {
    let lower = filename_or_path.trim().to_ascii_lowercase();
    if lower.ends_with(".html") || lower.ends_with(".htm") || lower.ends_with(".xhtml") {
        "text/html"
    } else if lower.ends_with(".xml") {
        "application/xml"
    } else if lower.ends_with(".md") || lower.ends_with(".markdown") {
        "text/markdown"
    } else {
        "application/pdf"
    }
}

fn attachment_format_label(path: &Path) -> &'static str {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    match infer_attachment_content_type(name) {
        "text/html" => "HTML",
        "application/xml" => "XML",
        "text/markdown" => "Markdown",
        _ => "PDF",
    }
}

/// Editable JSON for a new child attachment of `parent_key` (imported file).
/// Infers `contentType` from `filename` extension (`.pdf`, `.html`/`.htm`,
/// `.xml`, `.md`).
pub fn attachment_item_payload(
    parent_key: &str,
    filename: &str,
    title: Option<&str>,
) -> serde_json::Value {
    attachment_item_payload_with_type(
        parent_key,
        filename,
        title,
        infer_attachment_content_type(filename),
    )
}

/// Editable JSON for a new child attachment with an explicit MIME `contentType`.
pub fn attachment_item_payload_with_type(
    parent_key: &str,
    filename: &str,
    title: Option<&str>,
    content_type: &str,
) -> serde_json::Value {
    serde_json::json!({
        "itemType": "attachment",
        "parentItem": parent_key,
        "linkMode": "imported_file",
        "title": title.unwrap_or(filename),
        "contentType": content_type,
        "filename": filename,
        "md5": serde_json::Value::Null,
        "mtime": serde_json::Value::Null,
    })
}

/// Step-1 form body: `md5`, `filename`, `filesize`, `mtime` (milliseconds, per docs).
pub fn upload_form_params(meta: &FileMeta, pdf_path: &Path) -> String {
    let name = pdf_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("paper.pdf");
    format!(
        "md5={}&filename={}&filesize={}&mtime={}",
        meta.md5,
        form(name),
        meta.size,
        meta.mtime_ms,
    )
}

/// Minimal `application/x-www-form-urlencoded` field encoder.
fn form(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'*' => {
                out.push(b as char)
            }
            b' ' => out.push_str("%20"),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// MD5 + byte size + mtime (ms since epoch) of a local file.
pub struct FileMeta {
    pub md5: String,
    pub size: u64,
    pub mtime_ms: u64,
}

pub fn compute_file_meta(path: &Path) -> Result<FileMeta> {
    use md5::{Digest as _, Md5};
    let bytes = std::fs::read(path)?;
    let mut hasher = Md5::new();
    hasher.update(&bytes);
    let md5 = hex::encode(hasher.finalize());
    let size = bytes.len() as u64;
    let mtime_ms = std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    Ok(FileMeta {
        md5,
        size,
        mtime_ms,
    })
}

/// Map a non-success Zotero response to a clear `FetchError::Zotero` message.
/// Keys are never logged: only status, Retry-After, and the response body.
async fn zotero_http_error(resp: reqwest::Response) -> FetchError {
    let status = resp.status();
    let retry_after = resp
        .headers()
        .get("Retry-After")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let body: String = resp
        .text()
        .await
        .ok()
        .map(|b| b.chars().take(300).collect())
        .unwrap_or_default();
    match status.as_u16() {
        401 => FetchError::Zotero(format!(
            "401: local API key missing, invalid, or already consumed (single-use keys are spent on first write); call probe() + authorize() again. body={body}"
        )),
        403 => FetchError::Zotero(format!(
            "403: write denied by user, or Local API disabled (Settings → Advanced → “Allow other applications…”). body={body}"
        )),
        409 => FetchError::Zotero(format!("409: target library is locked. body={body}")),
        412 => FetchError::Zotero(format!(
            "412 precondition failed: stale version or server-id mismatch (a different Zotero instance?); re-probe and re-authorize. body={body}"
        )),
        413 => FetchError::Zotero(format!("413: entity too large (file > 4 GB or storage quota). body={body}")),
        428 => FetchError::Zotero(
            "428 precondition required: Zotero-Server-ID (or a precondition header on /file) was not sent; run probe() first"
                .into(),
        ),
        429 => {
            let retry = retry_after.unwrap_or_else(|| "unknown".into());
            FetchError::Zotero(format!("429: too many requests; retry after {retry}s. body={body}"))
        }
        _ => FetchError::Zotero(format!("zotero {status}: {body}")),
    }
}

/// True when a Zotero REST API error indicates the endpoint is unsupported
/// (Zotero 6/7/8) or write-denied, and Tier 2 Connector fallback should run.
pub fn is_api_fallback_error(err: &FetchError) -> bool {
    match err {
        FetchError::Zotero(msg) => {
            msg.starts_with("403:")
                || msg.starts_with("428 ")
                || msg.contains("Zotero-Server-ID missing")
                || msg.contains("zotero 404 ")
                || msg.contains("zotero 405 ")
                || msg.contains("zotero 403 ")
        }
        _ => false,
    }
}

/// True when a Zotero HTTP error indicates Zotero desktop is unreachable/closed.
pub fn is_connect_or_timeout_error(err: &FetchError) -> bool {
    matches!(err, FetchError::Http(e) if e.is_connect() || e.is_timeout())
}

/// Construct a Tier 3 local-staging outcome without touching the verified file.
pub fn staged_locally_outcome(
    artifact_path: &Path,
    requested_collection: Option<String>,
    reason: &str,
) -> ZoteroWriteOutcome {
    ZoteroWriteOutcome {
        zotero_status: "staged_locally".to_string(),
        zotero_key: None,
        zotero_collection: requested_collection,
        message: Some(format!(
            "{reason}; verified artifact kept locally at {}",
            artifact_path.display()
        )),
    }
}

/// Build a Zotero Connector `saveItems` item payload with a caller-supplied
/// local item `id` (matched by `X-Metadata.parentItemID` in `saveAttachment`).
pub fn connector_item_payload(
    paper: &PaperRef,
    canonical: Option<&CanonicalFulltext>,
    local_item_id: &str,
) -> serde_json::Value {
    let mut item = journal_article_payload_from_canonical(paper, canonical);
    if let Some(obj) = item.as_object_mut() {
        obj.insert(
            "id".to_string(),
            serde_json::Value::String(local_item_id.to_string()),
        );
    }
    item
}

/// Escape non-ASCII characters in a JSON string using `\uXXXX` (and UTF-16
/// surrogate pairs above U+FFFF) so it is safe inside HTTP header values such
/// as `X-Metadata`.
pub fn json_ascii_escape(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for ch in json.chars() {
        if ch.is_ascii() {
            out.push(ch);
        } else {
            let mut buf = [0u16; 2];
            for unit in ch.encode_utf16(&mut buf) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

/// Parse collection targets returned by `POST /connector/getSelectedCollection`.
pub fn parse_connector_targets_json(raw: &serde_json::Value) -> Vec<ConnectorCollectionTarget> {
    let mut out = Vec::new();
    if let Some(arr) = raw.get("targets").and_then(|v| v.as_array()) {
        for item in arr {
            let Some(id) = item.get("id").cloned() else {
                continue;
            };
            let name = item
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("")
                .to_string();
            let level = item.get("level").and_then(|v| v.as_i64()).unwrap_or(0);
            let key = item
                .get("key")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            out.push(ConnectorCollectionTarget {
                id,
                name,
                level,
                key,
            });
        }
    }
    // Some Zotero versions return the active collection at top-level even if omitted from targets.
    if let (Some(id), Some(name)) = (
        raw.get("id"),
        raw.get("name").and_then(|v| v.as_str()).map(str::trim),
    ) {
        if !name.is_empty() && !out.iter().any(|t| &t.id == id) {
            out.push(ConnectorCollectionTarget {
                id: id.clone(),
                name: name.to_string(),
                level: 1,
                key: raw
                    .get("key")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string),
            });
        }
    }
    out
}

/// Match a user-supplied collection name, key, or target ID against targets
/// returned by `POST /connector/getSelectedCollection`.
pub fn match_connector_target<'a>(
    targets: &'a [ConnectorCollectionTarget],
    query: &str,
) -> Option<&'a ConnectorCollectionTarget> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return None;
    }
    // 1. Exact ID or key match (case-insensitive)
    if let Some(t) = targets.iter().find(|t| {
        let id_str = match &t.id {
            serde_json::Value::String(s) => s.as_str(),
            serde_json::Value::Number(n) => return n.to_string() == trimmed,
            _ => "",
        };
        id_str.eq_ignore_ascii_case(trimmed)
            || t.key
                .as_deref()
                .is_some_and(|k| k.eq_ignore_ascii_case(trimmed))
    }) {
        return Some(t);
    }
    // 2. Exact name match
    if let Some(t) = targets.iter().find(|t| t.name.trim() == trimmed) {
        return Some(t);
    }
    // 3. Case-insensitive name match
    let lower = trimmed.to_ascii_lowercase();
    targets
        .iter()
        .find(|t| t.name.trim().to_ascii_lowercase() == lower)
}

/// Parse collections JSON returned by `GET /users/0/collections`.
/// Tolerates both full Zotero API v3 shape (`{key, data: {name, parentCollection}}`)
/// and simplified flat shape (`{key, name, parentCollection}`).
pub fn parse_collections_json(raw: &serde_json::Value) -> Vec<ZoteroCollection> {
    let Some(arr) = raw.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let key = item
            .get("key")
            .and_then(|v| v.as_str())
            .or_else(|| {
                item.get("data")
                    .and_then(|d| d.get("key"))
                    .and_then(|v| v.as_str())
            })
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let name = item
            .get("data")
            .and_then(|d| d.get("name"))
            .and_then(|v| v.as_str())
            .or_else(|| item.get("name").and_then(|v| v.as_str()))
            .map(str::trim)
            .unwrap_or("");
        let parent_key = item
            .get("data")
            .and_then(|d| d.get("parentCollection"))
            .or_else(|| item.get("parentCollection"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        if let Some(key) = key {
            out.push(ZoteroCollection {
                key: key.to_string(),
                name: name.to_string(),
                parent_key,
            });
        }
    }
    out
}

/// Parse the `{"success": {"0": "<key>"}}` response of an item-creation POST.
fn parse_created_key(body: &serde_json::Value, what: &str) -> Result<String> {
    if let Some(failed) = body["failed"].as_object() {
        if !failed.is_empty() {
            return Err(FetchError::Zotero(format!(
                "{what}: item failed: {}",
                serde_json::to_string(failed).unwrap_or_default()
            )));
        }
    }
    if let Some(keys) = body["success"].as_object() {
        for k in keys.values() {
            if let Some(k) = k.as_str() {
                return Ok(k.to_string());
            }
        }
    }
    Err(FetchError::Zotero(format!(
        "{what}: no key under `success` in response {body}"
    )))
}

// ── tests: pure builders + a local TcpListener mock; no external network ─────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_payload_fields_and_fallbacks() {
        let paper = PaperRef {
            doi: Some("10.1000/xyz".into()),
            pmid: Some("123".into()),
            pmcid: Some("PMC123".into()),
            arxiv_id: Some("2401.00001".into()),
            title: Some("My Paper".into()),
            year: Some(2024),
            input: Some("doi:10.1000/xyz".into()),
        };
        let v = journal_article_payload(&paper);
        assert_eq!(v["itemType"], "journalArticle");
        assert_eq!(v["title"], "My Paper");
        assert_eq!(v["DOI"], "10.1000/xyz");
        assert!(
            v.get("doi").is_none(),
            "Zotero API v3 requires uppercase DOI"
        );
        assert_eq!(v["url"], "https://doi.org/10.1000/xyz");
        assert_eq!(v["date"], "2024");
        assert!(v.get("creators").is_none());
        assert!(v.get("publicationTitle").is_none());
        assert!(v.get("abstractNote").is_none());
        let extra = v["extra"].as_str().unwrap();
        assert!(extra.contains("PMID: 123"));
        assert!(extra.contains("PMCID: PMC123"));
        assert!(extra.contains("arXiv: 2401.00001"));
        assert!(extra.contains("Source: doi:10.1000/xyz"));

        // empty title → DOI fallback
        let bare = PaperRef {
            doi: Some("10.1/x".into()),
            ..Default::default()
        };
        assert_eq!(journal_article_payload(&bare)["title"], "10.1/x");

        // no identifiers at all → key() fallback ("unknown" for empty ref)
        let empty = PaperRef::default();
        assert_eq!(journal_article_payload(&empty)["title"], "unknown");
        assert!(journal_article_payload(&empty).get("url").is_none());
        assert!(journal_article_payload(&empty).get("date").is_none());

        // pmid-only: url falls back to PubMed
        let pmid_only = PaperRef {
            pmid: Some("456".into()),
            ..Default::default()
        };
        assert_eq!(
            journal_article_payload(&pmid_only)["url"],
            "https://pubmed.ncbi.nlm.nih.gov/456"
        );
    }

    #[test]
    fn journal_payload_from_canonical_enriches_confident_fields_only() {
        use crate::domain::Format;
        use crate::format_adapter::{CanonicalAuthor, CanonicalFulltext};

        let bare = PaperRef {
            doi: Some("10.1148/ryai.20250123".into()),
            ..Default::default()
        };
        let canonical = CanonicalFulltext {
            schema: "paperforge.canonical_fulltext.v1".into(),
            source_format: Format::JatsXml,
            source_sha256: None,
            doi: Some("10.1148/ryai.20250123".into()),
            pmid: Some("998877".into()),
            pmcid: Some("PMC11998877".into()),
            arxiv_id: None,
            title: "Knee MRI Meniscal Tear Deep Learning".into(),
            authors: vec![
                CanonicalAuthor {
                    name: "Zhang, Wei".into(),
                    affiliation: None,
                    orcid: None,
                },
                CanonicalAuthor {
                    name: "Li Chen".into(),
                    affiliation: None,
                    orcid: None,
                },
            ],
            journal: Some("Radiology & AI".into()),
            year: Some(2025),
            abstract_text: Some("Evaluates diagnostic sensitivity.".into()),
            keywords: Vec::new(),
            sections: Vec::new(),
            tables: Vec::new(),
            figures: Vec::new(),
            references: Vec::new(),
            provenance_note: "Synthesized from verified JATS XML".into(),
        };
        let v = journal_article_payload_from_canonical(&bare, Some(&canonical));
        assert_eq!(v["DOI"], "10.1148/ryai.20250123");
        assert_eq!(v["title"], "Knee MRI Meniscal Tear Deep Learning");
        assert_eq!(v["publicationTitle"], "Radiology & AI");
        assert_eq!(v["date"], "2025");
        assert_eq!(v["abstractNote"], "Evaluates diagnostic sensitivity.");
        assert_eq!(v["creators"][0]["lastName"], "Zhang");
        assert_eq!(v["creators"][0]["firstName"], "Wei");
        assert_eq!(v["creators"][1]["firstName"], "Li");
        assert_eq!(v["creators"][1]["lastName"], "Chen");
    }

    #[test]
    fn attachment_payload_shape() {
        let v = attachment_item_payload("ABCD2345", "paper.pdf", Some("T (PDF)"));
        assert_eq!(v["itemType"], "attachment");
        assert_eq!(v["parentItem"], "ABCD2345");
        assert_eq!(v["linkMode"], "imported_file");
        assert_eq!(v["contentType"], "application/pdf");
        assert_eq!(v["filename"], "paper.pdf");
        assert_eq!(v["title"], "T (PDF)");
        assert!(v["md5"].is_null() && v["mtime"].is_null());
        // title defaults to filename
        assert_eq!(
            attachment_item_payload("K", "f.pdf", None)["title"],
            "f.pdf"
        );

        // original-format MIME inference
        assert_eq!(
            attachment_item_payload("K", "article.html", None)["contentType"],
            "text/html"
        );
        assert_eq!(
            attachment_item_payload("K", "article.htm", None)["contentType"],
            "text/html"
        );
        assert_eq!(
            attachment_item_payload("K", "article.xml", None)["contentType"],
            "application/xml"
        );
        assert_eq!(
            attachment_item_payload("K", "article.md", None)["contentType"],
            "text/markdown"
        );
    }

    #[test]
    fn md5_known_vector_and_missing_file() {
        let p = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(p.path(), b"abc").unwrap();
        let meta = compute_file_meta(p.path()).unwrap();
        assert_eq!(meta.md5, "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(meta.size, 3);
        assert!(meta.mtime_ms > 0);

        let missing = compute_file_meta(Path::new("/definitely/not/here.pdf"));
        assert!(matches!(missing, Err(FetchError::Io(_))));
    }

    #[test]
    fn upload_form_params_encoding() {
        let meta = FileMeta {
            md5: "abc".into(),
            size: 7,
            mtime_ms: 1_700_000_000_000,
        };
        let p = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(p.path(), b"x").unwrap();
        let s = upload_form_params(&meta, p.path());
        assert!(s.starts_with("md5=abc&filename="));
        assert!(s.contains("filesize=7"));
        assert!(s.ends_with("&mtime=1700000000000"));
        // the filename part is urlencoded (temp name has no specials, so passthrough)
        let name = p.path().file_name().unwrap().to_str().unwrap();
        assert!(s.contains(&format!("filename={name}")));
    }

    #[test]
    fn form_encoder() {
        assert_eq!(form("a b/c"), "a%20b%2Fc");
        assert_eq!(form("plain-1.2_3*"), "plain-1.2_3*");
    }

    #[test]
    fn parse_created_key_shapes() {
        let ok = serde_json::json!({"success": {"0": "ABCDEF12"}, "unchanged": {}, "failed": {}});
        assert_eq!(parse_created_key(&ok, "t").unwrap(), "ABCDEF12");
        let failed = serde_json::json!({"success": {}, "unchanged": {}, "failed": {"0": {"code": 1, "message": "bad"}}});
        let e = parse_created_key(&failed, "t").unwrap_err();
        assert!(matches!(e, FetchError::Zotero(m) if m.contains("bad")));
        let empty = serde_json::json!({"success": {}, "unchanged": {}, "failed": {}});
        assert!(parse_created_key(&empty, "t").is_err());
    }

    #[test]
    fn base_url_normalization() {
        for input in [
            "http://localhost:23119",
            "http://localhost:23119/",
            "http://localhost:23119/api",
            "http://localhost:23119/api/",
        ] {
            let c = ZoteroClient::new(input).unwrap();
            assert_eq!(c.base_url(), "http://localhost:23119/api");
        }
        assert!(ZoteroClient::new("not a url").is_err());
    }

    /// Read one HTTP request (headers + body per Content-Length) off `stream`.
    async fn read_request(stream: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut buf: Vec<u8> = Vec::new();
        loop {
            let mut b = [0u8; 4096];
            let n = stream.read(&mut b).await.unwrap();
            assert!(n > 0, "connection closed while reading request");
            buf.extend_from_slice(&b[..n]);
            let headers_end = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap_or(0);
            if headers_end == 0 {
                continue;
            }
            let head = String::from_utf8_lossy(&buf[..headers_end]).into_owned();
            let len = head
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                })
                .unwrap_or(0);
            if buf.len() - (headers_end + 4) >= len {
                break;
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[tokio::test]
    async fn probe_request_shape_and_server_id_capture() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let (mut stream, _) = listener.accept().await.unwrap();
            let req = read_request(&mut stream).await;
            assert!(req.starts_with("GET /api/ HTTP/1.1"), "probe path: {req}");
            assert!(
                !req.contains("Zotero-Server-ID"),
                "probe must not send Server-ID: {req}"
            );
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nZotero-Server-ID: sPMHtLD6HHBd\r\nContent-Length: 0\r\n\r\n",
                )
                .await
                .unwrap();
        });
        let client = ZoteroClient::new(&format!("http://{addr}")).unwrap();
        let id = client.probe().await.unwrap();
        assert_eq!(id, "sPMHtLD6HHBd");
        assert_eq!(client.server_id().as_deref(), Some("sPMHtLD6HHBd"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn create_item_sends_key_and_server_id() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            // connection 1: probe
            let (mut s, _) = listener.accept().await.unwrap();
            let req = read_request(&mut s).await;
            assert!(req.starts_with("GET /api/ HTTP/1.1"), "probe first: {req}");
            s.write_all(b"HTTP/1.1 200 OK\r\nZotero-Server-ID: sPMH\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            drop(s);
            // connection 2: POST /api/users/0/items
            let (mut s, _) = listener.accept().await.unwrap();
            let req = read_request(&mut s).await;
            assert!(
                req.starts_with("POST /api/users/0/items HTTP/1.1"),
                "path: {req}"
            );
            assert!(
                req.to_ascii_lowercase().contains("zotero-server-id:"),
                "write needs Server-ID header: {req}"
            );
            assert!(
                req.contains("sPMH"),
                "Server-ID value sPMH must be present (case-sensitive): {req}"
            );
            assert!(
                req.to_ascii_lowercase().contains("zotero-api-key:"),
                "write needs API key header: {req}"
            );
            assert!(
                req.contains("localkey"),
                "API key value localkey must be present: {req}"
            );
            assert!(
                req.contains("\"itemType\":\"journalArticle\""),
                "body: {req}"
            );
            assert!(req.contains("\"collections\":[\"COLL1\"]"), "body: {req}");
            let body = r#"{"success":{"0":"KEY12345"},"unchanged":{},"failed":{}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nZotero-Server-ID: sPMH\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            s.write_all(resp.as_bytes()).await.unwrap();
            drop(s);
        });

        let client = ZoteroClient::new(&format!("http://{addr}")).unwrap();
        client.probe().await.unwrap();
        client.set_api_key(Some("localkey".into()));
        let paper = PaperRef {
            doi: Some("10.9/x".into()),
            title: Some("T".into()),
            ..Default::default()
        };
        let key = client.create_item(&paper, Some("COLL1")).await.unwrap();
        assert_eq!(key, "KEY12345");
        server.await.unwrap();
    }

    #[test]
    fn parse_collections_handles_v3_nested_and_flat_shapes() {
        let raw = serde_json::json!([
            {
                "key": "CERV1234",
                "data": { "name": "宫颈癌", "parentCollection": false }
            },
            {
                "key": "SUBC5678",
                "data": { "name": "MRI Radiomics", "parentCollection": "CERV1234" }
            },
            {
                "key": "FLAT9012",
                "name": "Inbox",
                "parentCollection": null
            },
            { "data": { "name": "MissingKey" } }
        ]);
        let cols = parse_collections_json(&raw);
        assert_eq!(cols.len(), 3);
        assert_eq!(cols[0].key, "CERV1234");
        assert_eq!(cols[0].name, "宫颈癌");
        assert_eq!(cols[0].parent_key, None);
        assert_eq!(cols[1].parent_key.as_deref(), Some("CERV1234"));
        assert_eq!(cols[2].key, "FLAT9012");
        assert_eq!(cols[2].name, "Inbox");
    }

    #[test]
    fn looks_like_zotero_key_checks_canonical_shape() {
        assert!(looks_like_zotero_key("ABCD1234"));
        assert!(looks_like_zotero_key("CERV9999"));
        assert!(!looks_like_zotero_key("宫颈癌"));
        assert!(!looks_like_zotero_key("Oncology"));
        assert!(!looks_like_zotero_key("ABC123"));
        assert!(!looks_like_zotero_key("ABCD12345"));
    }

    #[tokio::test]
    async fn resolve_collection_by_name_and_key_with_mock_api() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let body = serde_json::json!([
                { "key": "CERV1234", "data": { "name": "宫颈癌", "parentCollection": false } },
                { "key": "INBX5678", "data": { "name": "PaperForge Inbox", "parentCollection": false } }
            ])
            .to_string();
            for _ in 0..4 {
                let (mut s, _) = listener.accept().await.unwrap();
                let req = read_request(&mut s).await;
                assert!(
                    req.starts_with("GET /api/users/0/collections HTTP/1.1"),
                    "unexpected request: {req}"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                s.write_all(resp.as_bytes()).await.unwrap();
                drop(s);
            }
        });

        let client = ZoteroClient::new(&format!("http://{addr}")).unwrap();
        assert_eq!(
            client.resolve_collection_key("宫颈癌").await.unwrap(),
            "CERV1234"
        );
        assert_eq!(
            client
                .resolve_collection_key("paperforge inbox")
                .await
                .unwrap(),
            "INBX5678"
        );
        assert_eq!(
            client.resolve_collection_key("cerv1234").await.unwrap(),
            "CERV1234"
        );
        let err = client
            .resolve_collection_key("Nonexistent Collection")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("collection not found"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn resolve_collection_falls_back_for_key_like_when_list_fails() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_request(&mut s).await;
            s.write_all(
                b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            )
            .await
            .unwrap();
            drop(s);
        });

        let client = ZoteroClient::new(&format!("http://{addr}")).unwrap();
        assert_eq!(
            client.resolve_collection_key("ABCD1234").await.unwrap(),
            "ABCD1234"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn create_item_ignores_blank_collection_key() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let (mut s, _) = listener.accept().await.unwrap();
            let req = read_request(&mut s).await;
            assert!(
                !req.contains("\"collections\""),
                "blank collection should not be serialized: {req}"
            );
            let body = r#"{"success":{"0":"KEYBLANK"},"unchanged":{},"failed":{}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            s.write_all(resp.as_bytes()).await.unwrap();
            drop(s);
        });

        let client = ZoteroClient::new(&format!("http://{addr}")).unwrap();
        let paper = PaperRef {
            doi: Some("10.1000/blank".into()),
            title: Some("Blank".into()),
            ..Default::default()
        };
        let key = client.create_item(&paper, Some("   ")).await.unwrap();
        assert_eq!(key, "KEYBLANK");
        server.await.unwrap();
    }

    async fn read_request_raw(stream: &mut tokio::net::TcpStream) -> (String, Vec<u8>) {
        use tokio::io::AsyncReadExt;
        let mut buf: Vec<u8> = Vec::new();
        loop {
            let mut b = [0u8; 4096];
            let n = stream.read(&mut b).await.unwrap();
            assert!(n > 0, "connection closed while reading request");
            buf.extend_from_slice(&b[..n]);
            let Some(headers_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8_lossy(&buf[..headers_end]).into_owned();
            let len = head
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                })
                .unwrap_or(0);
            if buf.len() - (headers_end + 4) >= len {
                let body = buf[headers_end + 4..headers_end + 4 + len].to_vec();
                return (head, body);
            }
        }
    }

    #[test]
    fn json_ascii_escape_handles_cjk_and_astral_chars() {
        let raw = r#"{"title":"宫颈癌 MRI 😀"}"#;
        let escaped = json_ascii_escape(raw);
        assert!(escaped.is_ascii(), "must be pure ASCII: {escaped}");
        let decoded: serde_json::Value = serde_json::from_str(&escaped).unwrap();
        assert_eq!(decoded["title"], "宫颈癌 MRI 😀");
    }

    #[test]
    fn connector_targets_parse_and_match() {
        let raw = serde_json::json!({
            "libraryID": 1,
            "libraryName": "My Library",
            "id": 99,
            "name": "Active",
            "targets": [
                { "id": "L1", "name": "My Library", "level": 0 },
                { "id": "C42", "name": "宫颈癌", "level": 1, "key": "CERV1234" },
                { "id": 7, "name": "Knee MRI", "level": 1 }
            ]
        });
        let targets = parse_connector_targets_json(&raw);
        assert_eq!(targets.len(), 4);
        assert_eq!(
            match_connector_target(&targets, "宫颈癌").unwrap().id,
            "C42"
        );
        assert_eq!(
            match_connector_target(&targets, "cerv1234").unwrap().id,
            "C42"
        );
        assert_eq!(match_connector_target(&targets, "knee mri").unwrap().id, 7);
        assert_eq!(
            match_connector_target(&targets, "99").unwrap().name,
            "Active"
        );
        assert!(match_connector_target(&targets, "Nonexistent").is_none());
    }

    #[tokio::test]
    async fn attach_with_fallback_tier1_uses_zotero_10_api() {
        let pdf_file = tempfile::Builder::new().suffix(".pdf").tempfile().unwrap();
        let pdf_bytes = b"%PDF-1.4 tier1 test bytes".to_vec();
        std::fs::write(pdf_file.path(), &pdf_bytes).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let reply = |body: &str, extra: &str| {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{extra}Connection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
            };
            // 1. GET /api/
            let (mut s, _) = listener.accept().await.unwrap();
            let (head, _) = read_request_raw(&mut s).await;
            assert!(head.starts_with("GET /api/ HTTP/1.1"), "{head}");
            s.write_all(reply("", "Zotero-Server-ID: srv10\r\n").as_bytes())
                .await
                .unwrap();
            drop(s);
            // 2. POST /api/local/authorize
            let (mut s, _) = listener.accept().await.unwrap();
            let (head, _) = read_request_raw(&mut s).await;
            assert!(
                head.starts_with("POST /api/local/authorize HTTP/1.1"),
                "{head}"
            );
            s.write_all(reply(r#"{"key":"k10"}"#, "").as_bytes())
                .await
                .unwrap();
            drop(s);
            // 3. POST /api/users/0/items (parent)
            let (mut s, _) = listener.accept().await.unwrap();
            let (head, body) = read_request_raw(&mut s).await;
            assert!(
                head.starts_with("POST /api/users/0/items HTTP/1.1"),
                "{head}"
            );
            let body_s = String::from_utf8_lossy(&body);
            assert!(body_s.contains("journalArticle"), "{body_s}");
            s.write_all(reply(r#"{"success":{"0":"ITEM10AA"},"failed":{}}"#, "").as_bytes())
                .await
                .unwrap();
            drop(s);
            // 4. POST /api/users/0/items (attachment)
            let (mut s, _) = listener.accept().await.unwrap();
            let (head, _) = read_request_raw(&mut s).await;
            assert!(
                head.starts_with("POST /api/users/0/items HTTP/1.1"),
                "{head}"
            );
            s.write_all(reply(r#"{"success":{"0":"ATT10BB"},"failed":{}}"#, "").as_bytes())
                .await
                .unwrap();
            drop(s);
            // 5. POST /api/users/0/items/ATT10BB/file
            let (mut s, _) = listener.accept().await.unwrap();
            let (head, _) = read_request_raw(&mut s).await;
            assert!(
                head.starts_with("POST /api/users/0/items/ATT10BB/file HTTP/1.1"),
                "{head}"
            );
            s.write_all(reply(r#"{"exists":1}"#, "").as_bytes())
                .await
                .unwrap();
            drop(s);
        });

        let client = ZoteroClient::new(&format!("http://{addr}")).unwrap();
        let paper = PaperRef {
            doi: Some("10.1000/tier1".into()),
            title: Some("Tier 1 Paper".into()),
            ..Default::default()
        };
        let outcome = client
            .attach_with_fallback(&paper, pdf_file.path(), None, None)
            .await
            .unwrap();
        assert_eq!(outcome.zotero_status, "attached_api");
        assert_eq!(outcome.zotero_key.as_deref(), Some("ITEM10AA"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn attach_with_fallback_tier2_uses_connector_on_404_405_403() {
        for status_line in ["404 Not Found", "405 Method Not Allowed", "403 Forbidden"] {
            let pdf_file = tempfile::Builder::new().suffix(".pdf").tempfile().unwrap();
            let pdf_bytes = b"%PDF-1.4 \x00\x01\xff raw connector bytes".to_vec();
            let expected_bytes = pdf_bytes.clone();
            std::fs::write(pdf_file.path(), &pdf_bytes).unwrap();

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                // 1. GET /api/ -> 200 with Server-ID
                let (mut s, _) = listener.accept().await.unwrap();
                let (head, _) = read_request_raw(&mut s).await;
                assert!(head.starts_with("GET /api/ HTTP/1.1"), "{head}");
                s.write_all(b"HTTP/1.1 200 OK\r\nZotero-Server-ID: oldsrv\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
                    .await
                    .unwrap();
                drop(s);
                // 2. POST /api/local/authorize -> 200
                let (mut s, _) = listener.accept().await.unwrap();
                let (head, _) = read_request_raw(&mut s).await;
                assert!(
                    head.starts_with("POST /api/local/authorize HTTP/1.1"),
                    "{head}"
                );
                let auth = r#"{"key":"tmp"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{auth}",
                    auth.len()
                );
                s.write_all(resp.as_bytes()).await.unwrap();
                drop(s);
                // 3. GET /api/users/0/collections -> 200 (found collection key)
                let (mut s, _) = listener.accept().await.unwrap();
                let (head, _) = read_request_raw(&mut s).await;
                assert!(
                    head.starts_with("GET /api/users/0/collections HTTP/1.1"),
                    "{head}"
                );
                let cols =
                    r#"[{"key":"CERV1234","data":{"name":"宫颈癌","parentCollection":false}}]"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{cols}",
                    cols.len()
                );
                s.write_all(resp.as_bytes()).await.unwrap();
                drop(s);
                // 4. POST /api/users/0/items -> 404/405/403 (triggers Tier 2 Connector!)
                let (mut s, _) = listener.accept().await.unwrap();
                let (head, _) = read_request_raw(&mut s).await;
                assert!(
                    head.starts_with("POST /api/users/0/items HTTP/1.1"),
                    "{head}"
                );
                let err_resp = format!(
                    "HTTP/1.1 {status_line}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                );
                s.write_all(err_resp.as_bytes()).await.unwrap();
                drop(s);

                // 4. POST /connector/ping
                let (mut s, _) = listener.accept().await.unwrap();
                let (head, body) = read_request_raw(&mut s).await;
                assert!(head.starts_with("POST /connector/ping HTTP/1.1"), "{head}");
                assert_eq!(body, b"{}");
                s.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
                    .await
                    .unwrap();
                drop(s);

                // 5. POST /connector/saveItems
                let (mut s, _) = listener.accept().await.unwrap();
                let (head, body) = read_request_raw(&mut s).await;
                assert!(
                    head.starts_with("POST /connector/saveItems HTTP/1.1"),
                    "{head}"
                );
                let save_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let session_id = save_json["sessionID"].as_str().unwrap().to_string();
                let item_id = save_json["items"][0]["id"].as_str().unwrap().to_string();
                assert_eq!(save_json["items"][0]["DOI"], "10.1000/tier2");
                assert_eq!(save_json["items"][0]["title"], "宫颈癌 MRI");
                s.write_all(
                    b"HTTP/1.1 201 Created\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                )
                .await
                .unwrap();
                drop(s);

                // 6. POST /connector/getSelectedCollection
                let (mut s, _) = listener.accept().await.unwrap();
                let (head, _) = read_request_raw(&mut s).await;
                assert!(
                    head.starts_with("POST /connector/getSelectedCollection HTTP/1.1"),
                    "{head}"
                );
                let targets = serde_json::json!({
                    "libraryID": 1,
                    "libraryName": "My Library",
                    "targets": [
                        { "id": "L1", "name": "My Library", "level": 0 },
                        { "id": "C42", "name": "宫颈癌", "level": 1, "key": "CERV1234" }
                    ]
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{targets}",
                    targets.len()
                );
                s.write_all(resp.as_bytes()).await.unwrap();
                drop(s);

                // 7. POST /connector/updateSession
                let (mut s, _) = listener.accept().await.unwrap();
                let (head, body) = read_request_raw(&mut s).await;
                assert!(
                    head.starts_with("POST /connector/updateSession HTTP/1.1"),
                    "{head}"
                );
                let upd: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(upd["sessionID"], session_id);
                assert_eq!(upd["target"], "C42");
                s.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
                    .await
                    .unwrap();
                drop(s);

                // 8. POST /connector/saveAttachment
                let (mut s, _) = listener.accept().await.unwrap();
                let (head, body) = read_request_raw(&mut s).await;
                assert!(
                    head.starts_with("POST /connector/saveAttachment HTTP/1.1"),
                    "{head}"
                );
                let head_lower = head.to_ascii_lowercase();
                assert!(
                    head_lower.contains("x-zotero-connector-api-version: 2"),
                    "{head}"
                );
                assert!(
                    head_lower.contains("content-type: application/pdf"),
                    "{head}"
                );
                let meta_line = head
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("x-metadata:"))
                    .unwrap();
                let meta_val = meta_line.split_once(':').unwrap().1.trim();
                let meta: serde_json::Value = serde_json::from_str(meta_val).unwrap();
                assert_eq!(meta["sessionID"], session_id);
                assert_eq!(meta["parentItemID"], item_id);
                assert_eq!(meta["title"], "宫颈癌 MRI (PDF)");
                assert_eq!(body, expected_bytes);
                s.write_all(
                    b"HTTP/1.1 201 Created\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                )
                .await
                .unwrap();
                drop(s);
            });

            let client = ZoteroClient::new(&format!("http://{addr}")).unwrap();
            let paper = PaperRef {
                doi: Some("10.1000/tier2".into()),
                title: Some("宫颈癌 MRI".into()),
                ..Default::default()
            };
            let outcome = client
                .attach_with_fallback(&paper, pdf_file.path(), None, Some("宫颈癌"))
                .await
                .unwrap();
            assert_eq!(
                outcome.zotero_status, "attached_connector",
                "for {status_line}"
            );
            assert!(outcome.zotero_key.is_some());
            assert_eq!(outcome.zotero_collection.as_deref(), Some("宫颈癌"));
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn attach_with_fallback_tier3_stages_locally_when_zotero_offline() {
        let pdf_file = tempfile::Builder::new().suffix(".pdf").tempfile().unwrap();
        let pdf_bytes = b"%PDF-1.4 keep me safe locally".to_vec();
        std::fs::write(pdf_file.path(), &pdf_bytes).unwrap();

        // Bind and immediately drop so the port is closed (connection refused).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let client = ZoteroClient::new(&format!("http://{addr}")).unwrap();
        let paper = PaperRef {
            doi: Some("10.1000/offline".into()),
            title: Some("Offline Paper".into()),
            ..Default::default()
        };
        let outcome = client
            .attach_with_fallback(&paper, pdf_file.path(), None, Some("Inbox"))
            .await
            .unwrap();
        assert_eq!(outcome.zotero_status, "staged_locally");
        assert!(outcome.zotero_key.is_none());
        assert_eq!(outcome.zotero_collection.as_deref(), Some("Inbox"));
        assert!(outcome
            .message
            .as_deref()
            .is_some_and(|m| m.contains("kept locally")));
        assert_eq!(std::fs::read(pdf_file.path()).unwrap(), pdf_bytes);
    }

    #[tokio::test]
    async fn resolve_collection_auto_creates_missing_collection_via_post() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let reply = |body: &str, extra: &str| {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{extra}Connection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
            };
            // 1. GET /api/ -> probe server ID
            let (mut s, _) = listener.accept().await.unwrap();
            let (head, _) = read_request_raw(&mut s).await;
            assert!(head.starts_with("GET /api/ HTTP/1.1"), "{head}");
            s.write_all(reply("", "Zotero-Server-ID: srv10\r\n").as_bytes())
                .await
                .unwrap();
            drop(s);

            // 2. GET /api/users/0/collections -> missing "pf-inbox"
            let (mut s, _) = listener.accept().await.unwrap();
            let (head, _) = read_request_raw(&mut s).await;
            assert!(
                head.starts_with("GET /api/users/0/collections HTTP/1.1"),
                "{head}"
            );
            let existing = r#"[{"key":"OTHER001","data":{"name":"Existing"}}]"#;
            s.write_all(reply(existing, "").as_bytes()).await.unwrap();
            drop(s);

            // 3. POST /api/users/0/collections -> auto-create [{"name":"pf-inbox"}]
            let (mut s, _) = listener.accept().await.unwrap();
            let (head, body) = read_request_raw(&mut s).await;
            assert!(
                head.starts_with("POST /api/users/0/collections HTTP/1.1"),
                "{head}"
            );
            let head_lower = head.to_ascii_lowercase();
            assert!(head_lower.contains("zotero-server-id: srv10"), "{head}");
            assert!(head_lower.contains("zotero-api-key: key10"), "{head}");
            let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(payload, serde_json::json!([{ "name": "pf-inbox" }]));
            s.write_all(
                reply(
                    r#"{"success":{"0":"PFINBOX1"},"unchanged":{},"failed":{}}"#,
                    "",
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            drop(s);
        });

        let client = ZoteroClient::new(&format!("http://{addr}")).unwrap();
        client.probe().await.unwrap();
        client.set_api_key(Some("key10".into()));
        let key = client.resolve_collection_key("pf-inbox").await.unwrap();
        assert_eq!(key, "PFINBOX1");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn connector_missing_collection_reports_fallback_to_selected_collection() {
        let pdf_file = tempfile::Builder::new().suffix(".pdf").tempfile().unwrap();
        std::fs::write(pdf_file.path(), b"%PDF-1.4 connector fallback test").unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            // 1. POST /connector/ping
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_request_raw(&mut s).await;
            s.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            drop(s);
            // 2. POST /connector/saveItems
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_request_raw(&mut s).await;
            s.write_all(b"HTTP/1.1 201 Created\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            drop(s);
            // 3. POST /connector/getSelectedCollection -> does NOT contain "pf-inbox"
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_request_raw(&mut s).await;
            let body = r#"{"targets":[{"id":"L1","name":"My Library","level":0}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            s.write_all(resp.as_bytes()).await.unwrap();
            drop(s);
            // 4. POST /connector/saveAttachment
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_request_raw(&mut s).await;
            s.write_all(b"HTTP/1.1 201 Created\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            drop(s);
        });

        let client = ZoteroClient::new(&format!("http://{addr}")).unwrap();
        let paper = PaperRef {
            doi: Some("10.1000/conn-fallback".into()),
            title: Some("Connector Fallback Test".into()),
            ..Default::default()
        };
        let outcome = client
            .attach_via_connector(&paper, pdf_file.path(), None, Some("pf-inbox"))
            .await
            .unwrap();
        assert_eq!(outcome.zotero_status, "attached_connector");
        assert!(outcome.zotero_collection.is_none());
        let msg = outcome.message.as_deref().unwrap_or("");
        assert!(
            msg.contains("pf-inbox") && msg.contains("currently selected Zotero collection"),
            "expected honest fallback message, got: {msg}"
        );
        server.await.unwrap();
    }
}
