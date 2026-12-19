//! SQLite ledger: attempt history, job results, host cooldowns, and the negative cache.

use rusqlite::{params, Connection, Result as SqlResult};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::{Mutex, RwLock};

use crate::domain::{Format, OutcomeStatus, PaperRef, PaperResult, ProviderId, Verification};
use crate::error::{FetchError, Result};
use crate::http::redact_url;

#[derive(Default)]
struct HotCache {
    local: HashMap<(String, Format), Option<LocalCacheEntry>>,
    cooldowns: HashMap<String, i64>,
    cooldowns_hydrated: bool,
    negative: HashMap<(String, ProviderId), Option<(OutcomeStatus, i64)>>,
}

pub struct Ledger {
    conn: Mutex<Connection>,
    hot: RwLock<HotCache>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LocalCacheEntry {
    pub path: String,
    pub size: u64,
    pub mtime_ns: u64,
    pub sha256: String,
    pub version: Option<crate::domain::Version>,
    pub verification: Verification,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct PendingRow {
    pub job_id: String,
    pub paper_key: String,
    pub input: String,
    pub status: String,
    pub next_action: Option<String>,
    pub message: Option<String>,
    pub created_at: i64,
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS attempts(
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    job_id TEXT NOT NULL,
    paper_key TEXT NOT NULL,
    provider TEXT NOT NULL,
    url_redacted TEXT NOT NULL,
    status TEXT NOT NULL,
    http_status INTEGER,
    elapsed_ms INTEGER NOT NULL DEFAULT 0,
    bytes INTEGER NOT NULL DEFAULT 0,
    reason TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS results(
    job_id TEXT NOT NULL,
    paper_key TEXT NOT NULL,
    input TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL,
    next_action TEXT,
    message TEXT,
    created_at INTEGER NOT NULL,
    PRIMARY KEY(job_id, paper_key)
);
CREATE TABLE IF NOT EXISTS host_cooldowns(
    host TEXT PRIMARY KEY,
    until_epoch INTEGER NOT NULL,
    reason TEXT NOT NULL DEFAULT '',
    updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS negative_cache(
    paper_key TEXT NOT NULL,
    provider TEXT NOT NULL,
    status TEXT NOT NULL,
    expires_at INTEGER NOT NULL,
    PRIMARY KEY(paper_key, provider)
);
CREATE TABLE IF NOT EXISTS local_cache(
    paper_key TEXT NOT NULL,
    format TEXT NOT NULL,
    path TEXT NOT NULL,
    size INTEGER NOT NULL,
    mtime_ns INTEGER NOT NULL,
    sha256 TEXT NOT NULL,
    verification TEXT NOT NULL,
    version TEXT,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY(paper_key, format)
);
CREATE INDEX IF NOT EXISTS idx_attempts_job ON attempts(job_id);
CREATE INDEX IF NOT EXISTS idx_negative_expires ON negative_cache(expires_at);
CREATE TABLE IF NOT EXISTS job_checkpoints(
    job_id TEXT PRIMARY KEY,
    name TEXT NOT NULL DEFAULT '',
    state TEXT NOT NULL DEFAULT '',
    strategy TEXT NOT NULL DEFAULT '',
    created_at_ms INTEGER NOT NULL DEFAULT 0,
    updated_at_ms INTEGER NOT NULL DEFAULT 0,
    paused_accum_ms INTEGER NOT NULL DEFAULT 0,
    paused_at_ms INTEGER,
    order_json TEXT NOT NULL DEFAULT '[]',
    unlock_groups_json TEXT NOT NULL DEFAULT '{}'
);
CREATE TABLE IF NOT EXISTS job_paper_checkpoints(
    job_id TEXT NOT NULL,
    paper_key TEXT NOT NULL,
    record_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(job_id, paper_key)
);
"#;

/// Scalar job-row snapshot for the incremental checkpoint store. `order_json` /
/// `unlock_groups_json` are `None` on per-paper upserts so a single-paper
/// transition never re-serializes the full order/group payloads.
#[derive(Debug, Clone, PartialEq)]
pub struct JobCheckpointMeta {
    pub job_id: String,
    pub name: String,
    pub state: String,
    pub strategy: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub paused_accum_ms: i64,
    pub paused_at_ms: Option<i64>,
    pub order_json: Option<String>,
    pub unlock_groups_json: Option<String>,
}

/// One per-paper checkpoint row (opaque JSON owned by `state_machine`).
#[derive(Debug, Clone, PartialEq)]
pub struct JobCheckpointPaper {
    pub paper_key: String,
    pub record_json: String,
    pub updated_at_ms: i64,
}

/// Incremental SQLite checkpoint store for batch jobs, sharing the ledger DB
/// file. One `job_checkpoints` row per job plus one `job_paper_checkpoints`
/// row per changed paper, written in a single WAL transaction.
pub struct JobCheckpointStore {
    conn: Mutex<Connection>,
}

impl JobCheckpointStore {
    pub fn open(path: &std::path::Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(SCHEMA)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000; PRAGMA synchronous=NORMAL;",
        )?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| FetchError::Provider("job checkpoint store lock poisoned".into()))
    }

    /// Upsert the job row plus `papers` (only the changed papers on the hot
    /// path; all papers on full checkpoints) in one transaction.
    pub fn upsert_checkpoint(
        &self,
        meta: &JobCheckpointMeta,
        papers: &[JobCheckpointPaper],
    ) -> Result<()> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        // `order_json`/`unlock_groups_json` are only touched when present, so
        // per-paper upserts preserve the values written at creation.
        let mut set = String::from(
            "name=excluded.name, state=excluded.state, strategy=excluded.strategy, created_at_ms=excluded.created_at_ms, updated_at_ms=excluded.updated_at_ms, paused_accum_ms=excluded.paused_accum_ms, paused_at_ms=excluded.paused_at_ms",
        );
        if meta.order_json.is_some() {
            set.push_str(", order_json=excluded.order_json");
        }
        if meta.unlock_groups_json.is_some() {
            set.push_str(", unlock_groups_json=excluded.unlock_groups_json");
        }
        // Timestamp guard: a late-arriving older snapshot (persisted after the
        // jobs lock was released) must not overwrite a newer row.
        let sql = format!(
            "INSERT INTO job_checkpoints(job_id, name, state, strategy, created_at_ms, updated_at_ms, paused_accum_ms, paused_at_ms, order_json, unlock_groups_json) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10) ON CONFLICT(job_id) DO UPDATE SET {set} WHERE excluded.updated_at_ms >= job_checkpoints.updated_at_ms"
        );
        tx.execute(
            &sql,
            params![
                meta.job_id,
                meta.name,
                meta.state,
                meta.strategy,
                meta.created_at_ms,
                meta.updated_at_ms,
                meta.paused_accum_ms,
                meta.paused_at_ms,
                meta.order_json.as_deref().unwrap_or("[]"),
                meta.unlock_groups_json.as_deref().unwrap_or("{}"),
            ],
        )?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO job_paper_checkpoints(job_id, paper_key, record_json, updated_at_ms) VALUES(?1,?2,?3,?4) ON CONFLICT(job_id, paper_key) DO UPDATE SET record_json=excluded.record_json, updated_at_ms=excluded.updated_at_ms WHERE excluded.updated_at_ms >= job_paper_checkpoints.updated_at_ms",
            )?;
            for paper in papers {
                stmt.execute(params![
                    meta.job_id,
                    paper.paper_key,
                    paper.record_json,
                    paper.updated_at_ms,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Load all checkpoint jobs with their per-paper rows.
    pub fn load_all_checkpoints(
        &self,
    ) -> Result<Vec<(JobCheckpointMeta, Vec<JobCheckpointPaper>)>> {
        let conn = self.lock()?;
        let mut jobs: Vec<JobCheckpointMeta> = Vec::new();
        {
            let mut stmt = conn.prepare(
                "SELECT job_id, name, state, strategy, created_at_ms, updated_at_ms, paused_accum_ms, paused_at_ms, order_json, unlock_groups_json FROM job_checkpoints ORDER BY job_id",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok(JobCheckpointMeta {
                    job_id: r.get(0)?,
                    name: r.get(1)?,
                    state: r.get(2)?,
                    strategy: r.get(3)?,
                    created_at_ms: r.get(4)?,
                    updated_at_ms: r.get(5)?,
                    paused_accum_ms: r.get(6)?,
                    paused_at_ms: r.get(7)?,
                    order_json: Some(r.get(8)?),
                    unlock_groups_json: Some(r.get(9)?),
                })
            })?;
            for row in rows {
                jobs.push(row?);
            }
        }
        let mut paper_stmt = conn.prepare(
            "SELECT paper_key, record_json, updated_at_ms FROM job_paper_checkpoints WHERE job_id=?1 ORDER BY paper_key",
        )?;
        let mut out = Vec::with_capacity(jobs.len());
        for job in jobs {
            let mut papers = Vec::new();
            let rows = paper_stmt.query_map(params![job.job_id], |r| {
                Ok(JobCheckpointPaper {
                    paper_key: r.get(0)?,
                    record_json: r.get(1)?,
                    updated_at_ms: r.get(2)?,
                })
            })?;
            for row in rows {
                papers.push(row?);
            }
            out.push((job, papers));
        }
        Ok(out)
    }
}

/// Serialize a snake/SCREAMING_SNAKE enum to its bare string form (`"openalex"`, not `"\"openalex\""`).
fn enum_str<T: Serialize>(v: &T) -> Result<String> {
    Ok(serde_json::to_string(v)?.trim_matches('"').to_string())
}

/// Parse a bare enum string back into a serde-serializable enum.
fn from_enum_str<T: DeserializeOwned>(s: &str) -> Result<T> {
    Ok(serde_json::from_str(&format!("\"{s}\""))?)
}

fn now_unix() -> i64 {
    // ponytail: sub-second resolution not needed for a fetch ledger; switch to millis if two cooldowns ever collide within one second.
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

impl Ledger {
    /// Open (or create) the ledger file, creating the parent directory if missing.
    pub fn open(path: &std::path::Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(SCHEMA)?;
        Self::migrate_local_cache_version(&conn)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000; PRAGMA synchronous=NORMAL; PRAGMA cache_size=-16000; PRAGMA temp_store=MEMORY;",
        )?;
        let hot = Self::hydrate_hot_cache(&conn);
        Ok(Self {
            conn: Mutex::new(conn),
            hot: RwLock::new(hot),
        })
    }

    /// Open an in-memory ledger (no WAL; pragmas don't apply).
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        Self::migrate_local_cache_version(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            hot: RwLock::new(HotCache {
                cooldowns_hydrated: true,
                ..Default::default()
            }),
        })
    }

    fn migrate_local_cache_version(conn: &Connection) -> Result<()> {
        let has_version = {
            let mut stmt = conn.prepare("PRAGMA table_info(local_cache)")?;
            let found = stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .any(|column| column.is_ok_and(|name| name == "version"));
            found
        };
        if !has_version {
            conn.execute("ALTER TABLE local_cache ADD COLUMN version TEXT", [])?;
        }
        Ok(())
    }

    fn hydrate_hot_cache(conn: &Connection) -> HotCache {
        let mut hot = HotCache {
            cooldowns_hydrated: true,
            ..Default::default()
        };
        if let Ok(mut stmt) =
            conn.prepare("SELECT host, until_epoch FROM host_cooldowns WHERE until_epoch>?1")
        {
            if let Ok(rows) = stmt.query_map(params![now_unix()], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            }) {
                for row in rows.flatten() {
                    hot.cooldowns.insert(row.0.to_ascii_lowercase(), row.1);
                }
            }
        }
        hot
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| FetchError::Provider("ledger lock poisoned".into()))
    }

    /// Append one provider attempt. The URL is redacted before storage.
    pub fn record_attempt(
        &self,
        job_id: &str,
        paper_key: &str,
        attempt: &crate::domain::Attempt,
    ) -> Result<()> {
        let conn = self.lock()?;
        let provider = enum_str(&attempt.provider)?;
        let status = enum_str(&attempt.status)?;
        let mut stmt = conn.prepare_cached(
            "INSERT INTO attempts(job_id, paper_key, provider, url_redacted, status, http_status, elapsed_ms, bytes, reason, created_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        )?;
        stmt.execute(params![
            job_id,
            paper_key,
            provider,
            redact_url(&attempt.url),
            status,
            attempt.http_status.map(i32::from),
            attempt.elapsed_ms as i64,
            attempt.bytes as i64,
            attempt.reason,
            now_unix(),
        ])?;
        Ok(())
    }

    /// Upsert the result for one job+paper (latest wins).
    pub fn record_result(
        &self,
        job_id: &str,
        paper: &PaperRef,
        result: &PaperResult,
    ) -> Result<()> {
        let conn = self.lock()?;
        let input = paper.input.clone().unwrap_or_else(|| paper.key());
        let status = enum_str(&result.status)?;
        let mut stmt = conn.prepare_cached(
            "INSERT OR REPLACE INTO results(job_id, paper_key, input, status, next_action, message, created_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7)",
        )?;
        stmt.execute(params![
            job_id,
            paper.key(),
            input,
            status,
            result.next_action,
            result.message,
            now_unix()
        ])?;
        Ok(())
    }

    /// Record a `(source x publisher)` negative cache entry with TTL so a
    /// known-unentitled source+publisher pair is not repeatedly hit.
    pub fn set_source_publisher_negative(
        &self,
        publisher: &str,
        provider: ProviderId,
        status: OutcomeStatus,
        expires_at_epoch_secs: i64,
    ) -> Result<()> {
        let key = format!("pub:{}", publisher.to_ascii_lowercase());
        self.set_negative(&key, provider, status, expires_at_epoch_secs)
    }

    pub fn get_source_publisher_negative(
        &self,
        publisher: &str,
        provider: ProviderId,
        now_epoch_secs: i64,
    ) -> Result<Option<OutcomeStatus>> {
        let key = format!("pub:{}", publisher.to_ascii_lowercase());
        self.get_negative(&key, provider, now_epoch_secs)
    }

    /// Record a host cooldown; a later call for the same host overwrites it.
    pub fn set_cooldown(&self, host: &str, until_epoch_secs: i64, reason: &str) -> Result<()> {
        let host_key = host.to_ascii_lowercase();
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO host_cooldowns(host, until_epoch, reason, updated_at) VALUES(?1,?2,?3,?4)
             ON CONFLICT(host) DO UPDATE SET until_epoch=excluded.until_epoch, reason=excluded.reason, updated_at=excluded.updated_at",
            params![host_key, until_epoch_secs, reason, now_unix()],
        )?;
        drop(conn);
        if let Ok(mut hot) = self.hot.write() {
            hot.cooldowns.insert(host_key, until_epoch_secs);
        }
        Ok(())
    }

    /// Active cooldown expiry for a host, or `None` if none / already expired.
    pub fn get_cooldown(&self, host: &str) -> Result<Option<i64>> {
        let host_key = host.to_ascii_lowercase();
        let now = now_unix();
        if let Ok(hot) = self.hot.read() {
            if hot.cooldowns_hydrated {
                return Ok(hot
                    .cooldowns
                    .get(&host_key)
                    .copied()
                    .filter(|&until| until > now));
            }
        }
        let conn = self.lock()?;
        let until: Option<i64> = conn
            .query_row(
                "SELECT until_epoch FROM host_cooldowns WHERE host=?1 AND until_epoch>?2",
                params![host_key, now],
                |r| r.get(0),
            )
            .ok();
        Ok(until)
    }

    /// List active host cooldowns for restoring in-memory limiters at startup.
    pub fn active_cooldowns(&self, now_epoch_secs: i64) -> Result<Vec<(String, i64, String)>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT host, until_epoch, reason FROM host_cooldowns WHERE until_epoch>?1 ORDER BY host",
        )?;
        let rows = stmt.query_map(params![now_epoch_secs], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        Ok(rows.collect::<SqlResult<Vec<_>>>()?)
    }

    /// Clear a host cooldown (e.g. after user completes one-shot manual unlock).
    pub fn clear_cooldown(&self, host: &str) -> Result<()> {
        let host_key = host.to_ascii_lowercase();
        let conn = self.lock()?;
        conn.execute(
            "DELETE FROM host_cooldowns WHERE host=?1",
            params![host_key],
        )?;
        drop(conn);
        if let Ok(mut hot) = self.hot.write() {
            hot.cooldowns.remove(&host_key);
        }
        Ok(())
    }

    /// Clear all stored host cooldowns (e.g. after explicit auth reload).
    pub fn clear_all_cooldowns(&self) -> Result<()> {
        let conn = self.lock()?;
        conn.execute("DELETE FROM host_cooldowns", [])?;
        drop(conn);
        if let Ok(mut hot) = self.hot.write() {
            hot.cooldowns.clear();
        }
        Ok(())
    }

    /// Clear negative cache entries for one paper (e.g. after auth reload).
    pub fn clear_negative_for_paper(&self, key: &str) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "DELETE FROM negative_cache WHERE paper_key=?1",
            params![key],
        )?;
        drop(conn);
        if let Ok(mut hot) = self.hot.write() {
            hot.negative.retain(|(k, _), _| k != key);
        }
        Ok(())
    }

    /// Clear all negative cache entries (e.g. after credentials/cookies change).
    pub fn clear_all_negative(&self) -> Result<()> {
        let conn = self.lock()?;
        conn.execute("DELETE FROM negative_cache", [])?;
        drop(conn);
        if let Ok(mut hot) = self.hot.write() {
            hot.negative.clear();
        }
        Ok(())
    }

    /// Read a cached verification/hash entry for a local artifact path (hot-cached in memory).
    pub fn get_local_cache(
        &self,
        paper_key: &str,
        format: Format,
    ) -> Result<Option<LocalCacheEntry>> {
        let cache_key = (paper_key.to_string(), format);
        if let Ok(hot) = self.hot.read() {
            if let Some(entry) = hot.local.get(&cache_key) {
                return Ok(entry.clone());
            }
        }
        let conn = self.lock()?;
        let format_s = enum_str(&format)?;
        let row = conn
            .query_row(
                "SELECT path, size, mtime_ns, sha256, verification, version FROM local_cache WHERE paper_key=?1 AND format=?2",
                params![paper_key, format_s],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, Option<String>>(5)?,
                    ))
                },
            )
            .ok();
        drop(conn);
        let parsed = row.and_then(
            |(path, size, mtime_ns, sha256, verification_json, version)| {
                let verification: Verification = serde_json::from_str(&verification_json).ok()?;
                Some(LocalCacheEntry {
                    path,
                    size: size.max(0) as u64,
                    mtime_ns: mtime_ns.max(0) as u64,
                    sha256,
                    version: version.and_then(|v| from_enum_str(&v).ok()),
                    verification,
                })
            },
        );
        if let Ok(mut hot) = self.hot.write() {
            if hot.local.len() > 8192 {
                hot.local.clear();
            }
            hot.local.insert(cache_key, parsed.clone());
        }
        Ok(parsed)
    }

    /// Cache verification + content hash for a verified local artifact.
    #[allow(clippy::too_many_arguments)]
    pub fn put_local_cache(
        &self,
        paper_key: &str,
        format: Format,
        path: &std::path::Path,
        size: u64,
        mtime_ns: u64,
        sha256: &str,
        version: Option<crate::domain::Version>,
        verification: &Verification,
    ) -> Result<()> {
        let conn = self.lock()?;
        let format_s = enum_str(&format)?;
        let verification_json = serde_json::to_string(verification)?;
        let path_str = path.to_string_lossy().to_string();
        conn.execute(
            "INSERT INTO local_cache(paper_key, format, path, size, mtime_ns, sha256, verification, version, updated_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)
             ON CONFLICT(paper_key, format) DO UPDATE SET
               path=excluded.path, size=excluded.size, mtime_ns=excluded.mtime_ns,
               sha256=excluded.sha256, verification=excluded.verification, version=excluded.version, updated_at=excluded.updated_at",
            params![
                paper_key,
                format_s,
                &path_str,
                size as i64,
                mtime_ns as i64,
                sha256,
                verification_json,
                version.map(|v| enum_str(&v)).transpose()?,
                now_unix(),
            ],
        )?;
        drop(conn);
        if let Ok(mut hot) = self.hot.write() {
            hot.local.insert(
                (paper_key.to_string(), format),
                Some(LocalCacheEntry {
                    path: path_str,
                    size,
                    mtime_ns,
                    sha256: sha256.to_string(),
                    version,
                    verification: verification.clone(),
                }),
            );
        }
        Ok(())
    }

    /// Record a negative outcome (e.g. not-entitled) for a paper+provider with a TTL.
    pub fn set_negative(
        &self,
        key: &str,
        provider: ProviderId,
        status: OutcomeStatus,
        expires_at_epoch_secs: i64,
    ) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO negative_cache(paper_key, provider, status, expires_at) VALUES(?1,?2,?3,?4)
             ON CONFLICT(paper_key, provider) DO UPDATE SET status=excluded.status, expires_at=excluded.expires_at",
            params![key, enum_str(&provider)?, enum_str(&status)?, expires_at_epoch_secs],
        )?;
        drop(conn);
        if let Ok(mut hot) = self.hot.write() {
            hot.negative.insert(
                (key.to_string(), provider),
                Some((status, expires_at_epoch_secs)),
            );
        }
        Ok(())
    }

    /// Stored negative status if still unexpired at `now`, else `None`.
    pub fn get_negative(
        &self,
        key: &str,
        provider: ProviderId,
        now_epoch_secs: i64,
    ) -> Result<Option<OutcomeStatus>> {
        let cache_key = (key.to_string(), provider);
        if let Ok(hot) = self.hot.read() {
            if let Some(cached) = hot.negative.get(&cache_key) {
                return Ok(cached
                    .filter(|(_, exp)| *exp > now_epoch_secs)
                    .map(|(st, _)| st));
            }
        }
        let conn = self.lock()?;
        let row: Option<(String, i64)> = conn
            .query_row(
                "SELECT status, expires_at FROM negative_cache WHERE paper_key=?1 AND provider=?2 AND expires_at>?3",
                params![key, enum_str(&provider)?, now_epoch_secs],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        drop(conn);
        let parsed = match row {
            Some((s, exp)) => Some((from_enum_str::<OutcomeStatus>(&s)?, exp)),
            None => None,
        };
        if let Ok(mut hot) = self.hot.write() {
            if hot.negative.len() > 8192 {
                hot.negative.clear();
            }
            hot.negative.insert(cache_key, parsed);
        }
        Ok(parsed.map(|(st, _)| st))
    }

    /// Results that are not terminal-success, newest first (for resuming interrupted jobs).
    pub fn list_pending(&self, limit: usize) -> Result<Vec<PendingRow>> {
        let conn = self.lock()?;
        let mut rows = conn.prepare(
            "SELECT job_id, paper_key, input, status, next_action, message, created_at
             FROM results
             WHERE status NOT IN ('FOUND_LOCAL','FETCHED_OA','FETCHED_TDM','FETCHED_INSTITUTION','FETCHED_BROWSER')
             ORDER BY created_at DESC LIMIT ?1",
        )?;
        let it = rows.query_map(params![limit as i64], |r| {
            Ok(PendingRow {
                job_id: r.get(0)?,
                paper_key: r.get(1)?,
                input: r.get(2)?,
                status: r.get(3)?,
                next_action: r.get(4)?,
                message: r.get(5)?,
                created_at: r.get(6)?,
            })
        })?;
        Ok(it.collect::<SqlResult<Vec<_>>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{Attempt, AttemptStatus, PaperRef, PaperResult, ProviderId, Verification};

    fn sample_attempt() -> Attempt {
        Attempt {
            provider: ProviderId::OpenAlex,
            url: "https://api.openalex.org/works?email=a@b.c&api_key=SECRET123".into(),
            status: AttemptStatus::Success,
            http_status: Some(200),
            elapsed_ms: 42,
            bytes: 1024,
            reason: String::new(),
        }
    }

    #[test]
    fn local_cache_preserves_version_and_migrates_existing_schema() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE local_cache(
                paper_key TEXT NOT NULL,
                format TEXT NOT NULL,
                path TEXT NOT NULL,
                size INTEGER NOT NULL,
                mtime_ns INTEGER NOT NULL,
                sha256 TEXT NOT NULL,
                verification TEXT NOT NULL,
                updated_at INTEGER NOT NULL,
                PRIMARY KEY(paper_key, format)
            );",
        )
        .unwrap();
        Ledger::migrate_local_cache_version(&conn).unwrap();
        assert!(conn.prepare("SELECT version FROM local_cache").is_ok());

        let ledger = Ledger::open_in_memory().unwrap();
        let verification = Verification {
            ok: true,
            ..Default::default()
        };
        ledger
            .put_local_cache(
                "doi:10.1/x",
                Format::Pdf,
                std::path::Path::new("paper.pdf"),
                10,
                20,
                "hash",
                Some(crate::domain::Version::Accepted),
                &verification,
            )
            .unwrap();
        assert_eq!(
            ledger
                .get_local_cache("doi:10.1/x", Format::Pdf)
                .unwrap()
                .unwrap()
                .version,
            Some(crate::domain::Version::Accepted)
        );
    }

    #[test]
    fn schema_init() {
        let l = Ledger::open_in_memory().unwrap();
        assert!(l.get_cooldown("nope.example").unwrap().is_none());
        assert!(l.list_pending(5).unwrap().is_empty());
    }

    #[test]
    fn attempt_redacts_url_and_stores_enum_strings() {
        let l = Ledger::open_in_memory().unwrap();
        l.record_attempt("job1", "doi:10.1/x", &sample_attempt())
            .unwrap();
        let c = l.lock().unwrap();
        let url: String = c
            .query_row("SELECT url_redacted FROM attempts", [], |r| r.get(0))
            .unwrap();
        assert!(url.contains("REDACTED"), "url not redacted: {url}");
        assert!(
            !url.contains("SECRET123"),
            "secret leaked into ledger: {url}"
        );
        assert_eq!(
            c.query_row::<String, _, _>("SELECT provider FROM attempts", [], |r| r.get(0))
                .unwrap(),
            "openalex"
        );
        assert_eq!(
            c.query_row::<String, _, _>("SELECT status FROM attempts", [], |r| r.get(0))
                .unwrap(),
            "success"
        );
    }

    #[test]
    fn result_upsert_and_pending_filter() {
        let l = Ledger::open_in_memory().unwrap();
        let paper = PaperRef::parse_input("10.1000/xyz").unwrap();
        let mut ok = PaperResult::new(&paper);
        ok.status = OutcomeStatus::FoundLocal;
        l.record_result("j", &paper, &ok).unwrap();
        assert!(
            l.list_pending(10).unwrap().is_empty(),
            "terminal status must not be pending"
        );

        let mut pending = PaperResult::new(&paper);
        pending.status = OutcomeStatus::NeedsLogin;
        pending.next_action = Some("login".into());
        l.record_result("j", &paper, &pending).unwrap(); // upsert overwrites
        let rows = l.list_pending(10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].job_id, "j");
        assert_eq!(rows[0].paper_key, paper.key());
        assert_eq!(rows[0].status, "NEEDS_LOGIN");
        assert_eq!(rows[0].next_action.as_deref(), Some("login"));
        assert_eq!(rows[0].input, "10.1000/xyz");
    }

    #[test]
    fn cooldown_upsert_and_expiry() {
        let l = Ledger::open_in_memory().unwrap();
        let now = now_unix();
        assert!(l.get_cooldown("evil.example").unwrap().is_none());
        l.set_cooldown("evil.example", now + 600, "403").unwrap();
        assert_eq!(l.get_cooldown("evil.example").unwrap(), Some(now + 600));
        l.set_cooldown("evil.example", now + 900, "again").unwrap();
        assert_eq!(
            l.get_cooldown("evil.example").unwrap(),
            Some(now + 900),
            "upsert must overwrite"
        );
        l.set_cooldown("evil.example", now - 10, "expired").unwrap();
        assert_eq!(
            l.get_cooldown("evil.example").unwrap(),
            None,
            "expired cooldown must not block"
        );
    }

    #[test]
    fn negative_cache_expiry() {
        let l = Ledger::open_in_memory().unwrap();
        let now = now_unix();
        l.set_negative(
            "doi:10.1/x",
            ProviderId::Elsevier,
            OutcomeStatus::NotEntitled,
            now + 60,
        )
        .unwrap();
        assert_eq!(
            l.get_negative("doi:10.1/x", ProviderId::Elsevier, now)
                .unwrap(),
            Some(OutcomeStatus::NotEntitled)
        );
        assert_eq!(
            l.get_negative("doi:10.1/x", ProviderId::Elsevier, now + 120)
                .unwrap(),
            None,
            "expired entry must miss"
        );
        assert_eq!(
            l.get_negative("doi:10.1/x", ProviderId::Wiley, now)
                .unwrap(),
            None,
            "other provider must miss"
        );
    }

    #[test]
    fn pending_limit_respected() {
        let l = Ledger::open_in_memory().unwrap();
        let a = PaperRef::parse_input("10.1/a").unwrap();
        let b = PaperRef::parse_input("10.1/b").unwrap();
        for p in [&a, &b] {
            let mut r = PaperResult::new(p);
            r.status = OutcomeStatus::NeedsLogin;
            l.record_result("j", p, &r).unwrap();
        }
        let rows = l.list_pending(1).unwrap();
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn job_checkpoint_upsert_loads_meta_and_papers_and_paper_only_preserves_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.sqlite");
        let store = JobCheckpointStore::open(&path).unwrap();
        let meta = JobCheckpointMeta {
            job_id: "job-1".into(),
            name: "Batch".into(),
            state: "running".into(),
            strategy: "legal_default".into(),
            created_at_ms: 100,
            updated_at_ms: 100,
            paused_accum_ms: 0,
            paused_at_ms: None,
            order_json: Some("[\"k1\",\"k2\"]".into()),
            unlock_groups_json: Some("{}".into()),
        };
        let paper = |key: &str, json: &str, at: i64| JobCheckpointPaper {
            paper_key: key.into(),
            record_json: json.into(),
            updated_at_ms: at,
        };
        store
            .upsert_checkpoint(&meta, &[paper("k1", "{\"state\":\"queued\"}", 100)])
            .unwrap();

        // Per-paper upsert (no order/groups payloads) updates scalar state and
        // the changed paper only, preserving order_json.
        let mut meta2 = meta.clone();
        meta2.state = "paused".into();
        meta2.updated_at_ms = 200;
        meta2.paused_at_ms = Some(200);
        meta2.order_json = None;
        meta2.unlock_groups_json = None;
        store
            .upsert_checkpoint(&meta2, &[paper("k2", "{\"state\":\"ready\"}", 200)])
            .unwrap();
        // Latest paper version wins on key conflict.
        store
            .upsert_checkpoint(&meta2, &[paper("k1", "{\"state\":\"failed\"}", 210)])
            .unwrap();
        // A stale (older-timestamp) snapshot must not overwrite the newer row.
        store
            .upsert_checkpoint(&meta2, &[paper("k1", "{\"state\":\"stale\"}", 50)])
            .unwrap();

        let loaded = store.load_all_checkpoints().unwrap();
        assert_eq!(loaded.len(), 1);
        let (m, papers) = &loaded[0];
        assert_eq!(m.job_id, "job-1");
        assert_eq!(m.state, "paused");
        assert_eq!(m.paused_at_ms, Some(200));
        assert_eq!(m.order_json.as_deref(), Some("[\"k1\",\"k2\"]"));
        assert_eq!(papers.len(), 2);
        assert_eq!(papers[0].record_json, "{\"state\":\"failed\"}");
        assert_eq!(papers[1].paper_key, "k2");

        // Reopening the same file sees the persisted rows.
        drop(store);
        let reopened = JobCheckpointStore::open(&path).unwrap();
        assert_eq!(reopened.load_all_checkpoints().unwrap().len(), 1);
    }

    #[test]
    fn fetched_institution_not_listed_as_pending_and_clear_cooldown_works() {
        let l = Ledger::open_in_memory().unwrap();
        let p = PaperRef::parse_input("10.1007/s11914-017-0384-x").unwrap();
        let mut ok = PaperResult::new(&p);
        ok.status = OutcomeStatus::FetchedInstitution;
        l.record_result("j1", &p, &ok).unwrap();
        assert!(
            l.list_pending(10).unwrap().is_empty(),
            "FETCHED_INSTITUTION must not appear in pending list"
        );

        let now = now_unix();
        l.set_cooldown("onlinelibrary.wiley.com", now + 300, "403")
            .unwrap();
        assert!(l.get_cooldown("onlinelibrary.wiley.com").unwrap().is_some());
        l.clear_cooldown("onlinelibrary.wiley.com").unwrap();
        assert!(l.get_cooldown("onlinelibrary.wiley.com").unwrap().is_none());
    }
}
