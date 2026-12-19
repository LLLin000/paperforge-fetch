//! In-memory adaptive per-host concurrency, spacing, and cooldown enforcement.
//!
//! Eliminates artificial static delays on loopback/local test hosts and fast
//! bulk metadata APIs while preserving strict floor intervals on polite APIs
//! (e.g. NCBI PMC / E-utilities / Europe PMC) and dynamically backing off only
//! the specific host that returns HTTP 429 / 503.

use crate::error::{FetchError, Result};
use crate::http::is_loopback_host;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const MAX_ADAPTIVE_INTERVAL: Duration = Duration::from_secs(8);
const CIRCUIT_BREAKER_THRESHOLD: u32 = 3;

#[derive(Debug, Clone, Default)]
struct Cooldown {
    until: Option<Instant>,
    reason: String,
}

#[derive(Debug, Clone)]
struct AdaptivePacing {
    extra_interval: Duration,
    consecutive_ok: u32,
    consecutive_blocks: u32,
}

impl Default for AdaptivePacing {
    fn default() -> Self {
        Self {
            extra_interval: Duration::ZERO,
            consecutive_ok: 0,
            consecutive_blocks: 0,
        }
    }
}

#[derive(Debug)]
struct HostState {
    semaphore: Arc<Semaphore>,
    next_slot: Mutex<Instant>,
    cooldown: Mutex<Cooldown>,
    pacing: Mutex<AdaptivePacing>,
}

pub struct RateLimiters {
    global: Arc<Semaphore>,
    hosts: Mutex<HashMap<String, Arc<HostState>>>,
    host_intervals: Mutex<HashMap<String, Duration>>,
    per_host: usize,
    min_interval: Duration,
}

pub struct RatePermit {
    _global: OwnedSemaphorePermit,
    _host: OwnedSemaphorePermit,
}

impl RateLimiters {
    pub fn new(max_global: usize, max_per_host: usize, min_interval: Duration) -> Self {
        Self {
            global: Arc::new(Semaphore::new(max_global.max(1))),
            hosts: Mutex::new(HashMap::new()),
            host_intervals: Mutex::new(HashMap::new()),
            per_host: max_per_host.max(1),
            min_interval,
        }
    }

    /// Enforce a stricter minimum spacing for one host across every caller,
    /// regardless of the per-provider interval passed to `acquire_with_interval`.
    pub fn set_host_interval(&self, host: &str, interval: Duration) {
        self.host_intervals
            .lock()
            .expect("host interval map poisoned")
            .insert(host.to_ascii_lowercase(), interval);
    }

    fn effective_interval(&self, host: &str, requested: Duration, state: &HostState) -> Duration {
        let enforced = self
            .host_intervals
            .lock()
            .expect("host interval map poisoned")
            .get(host)
            .copied();
        let adaptive_extra = state.pacing.lock().expect("pacing poisoned").extra_interval;

        // Loopback/local hosts skip artificial static pacing unless an explicit
        // per-host floor or adaptive 429 backoff is active.
        let base = if is_loopback_host(host) {
            enforced.unwrap_or(Duration::ZERO)
        } else if is_fast_bulk_oa_host(host) {
            let cap = Duration::from_millis(25);
            match enforced {
                Some(floor) => floor,
                None => requested.min(cap),
            }
        } else {
            match enforced {
                Some(value) => value.max(requested),
                None => requested,
            }
        };

        base.saturating_add(adaptive_extra)
            .min(MAX_ADAPTIVE_INTERVAL)
    }

    fn host_state(&self, host: &str) -> Arc<HostState> {
        let host_key = host.to_ascii_lowercase();
        let mut hosts = self.hosts.lock().expect("rate limiter map poisoned");
        let permits = if is_loopback_host(&host_key) {
            self.per_host.max(64)
        } else if is_fast_bulk_oa_host(&host_key) {
            self.per_host.max(10)
        } else {
            self.per_host
        };
        hosts
            .entry(host_key)
            .or_insert_with(|| {
                Arc::new(HostState {
                    semaphore: Arc::new(Semaphore::new(permits)),
                    next_slot: Mutex::new(Instant::now()),
                    cooldown: Mutex::new(Cooldown::default()),
                    pacing: Mutex::new(AdaptivePacing::default()),
                })
            })
            .clone()
    }

    fn check_cooldown(&self, host: &str, state: &HostState) -> Result<()> {
        let mut cooldown = state.cooldown.lock().expect("cooldown poisoned");
        if let Some(until) = cooldown.until {
            let now = Instant::now();
            if until > now {
                let secs = until.duration_since(now).as_secs().max(1);
                return Err(FetchError::HostBlocked {
                    host: host.to_string(),
                    secs,
                    reason: if cooldown.reason.is_empty() {
                        "host cooldown active".to_string()
                    } else {
                        cooldown.reason.clone()
                    },
                });
            }
            cooldown.until = None;
            cooldown.reason.clear();
        }
        Ok(())
    }

    /// Wait for global + per-host slots and the next host request slot.
    pub async fn acquire(&self, host: &str) -> Result<RatePermit> {
        self.acquire_with_interval(host, self.min_interval).await
    }

    /// Same as `acquire`, with a caller-specific minimum spacing for this host.
    ///
    /// Lock order (prevents global-slot starvation per Performance Blueprint B3):
    /// 1. Check host cooldown
    /// 2. Reserve host pacing slot & sleep WITHOUT holding any semaphore permits
    /// 3. Re-check host cooldown
    /// 4. Acquire per-host semaphore
    /// 5. Acquire global semaphore LAST (held strictly during actual network I/O)
    pub async fn acquire_with_interval(
        &self,
        host: &str,
        interval: Duration,
    ) -> Result<RatePermit> {
        let host_key = host.to_ascii_lowercase();
        let state = self.host_state(&host_key);
        self.check_cooldown(&host_key, &state)?;

        let effective = self.effective_interval(&host_key, interval, &state);
        if !effective.is_zero() {
            let slot = {
                let now = Instant::now();
                let mut next = state.next_slot.lock().expect("next_slot poisoned");
                let slot = if *next > now { *next } else { now };
                *next = slot + effective;
                slot
            };
            let wait = slot.saturating_duration_since(Instant::now());
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
        }

        // A cooldown may have been set while waiting for a slot.
        self.check_cooldown(&host_key, &state)?;

        let host_perm = state
            .semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| FetchError::Provider("host rate limiter closed".into()))?;
        let global = self
            .global
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| FetchError::Provider("global rate limiter closed".into()))?;

        // Final cooldown re-check after acquiring permits.
        self.check_cooldown(&host_key, &state)?;

        Ok(RatePermit {
            _global: global,
            _host: host_perm,
        })
    }

    /// Signal a successful response from `host`, smoothly decaying any prior
    /// adaptive rate-limit backoff (x0.8 after consecutive 2xx) and resetting
    /// the per-host batch circuit breaker.
    pub fn record_success(&self, host: &str) {
        let host_key = host.to_ascii_lowercase();
        let hosts = self.hosts.lock().expect("rate limiter map poisoned");
        let Some(state) = hosts.get(&host_key) else {
            return;
        };
        let mut pacing = state.pacing.lock().expect("pacing poisoned");
        pacing.consecutive_blocks = 0;
        if pacing.extra_interval.is_zero() {
            return;
        }
        pacing.consecutive_ok = pacing.consecutive_ok.saturating_add(1);
        if pacing.consecutive_ok >= 3 {
            let decayed_ms = ((pacing.extra_interval.as_millis() as f64) * 0.8) as u64;
            pacing.extra_interval = if decayed_ms < 25 {
                Duration::ZERO
            } else {
                Duration::from_millis(decayed_ms)
            };
            pacing.consecutive_ok = 0;
        }
    }

    /// Record a consecutive ip_blocked / 429 / 403-challenge hit on `host`.
    /// Returns `true` when the per-host batch circuit-breaker trips (>= 3
    /// consecutive blocks), signaling the router to park ONLY this publisher
    /// group without cancelling unrelated publishers in the batch.
    pub fn record_host_block(&self, host: &str, reason: &str) -> bool {
        let host_key = host.to_ascii_lowercase();
        let state = self.host_state(&host_key);
        let tripped = {
            let mut pacing = state.pacing.lock().expect("pacing poisoned");
            pacing.consecutive_ok = 0;
            pacing.consecutive_blocks = pacing.consecutive_blocks.saturating_add(1);
            pacing.consecutive_blocks >= CIRCUIT_BREAKER_THRESHOLD
        };
        if tripped {
            self.block_host(
                &host_key,
                Duration::from_secs(300),
                &format!("batch circuit-breaker tripped (3+ blocks): {reason}"),
            );
        }
        tripped
    }

    pub fn consecutive_blocks(&self, host: &str) -> u32 {
        let host_key = host.to_ascii_lowercase();
        let hosts = self.hosts.lock().expect("rate limiter map poisoned");
        hosts
            .get(&host_key)
            .map(|s| s.pacing.lock().expect("pacing poisoned").consecutive_blocks)
            .unwrap_or(0)
    }

    /// Signal an HTTP 429 / 503 throttling response from `host`, increasing
    /// adaptive pacing strictly for that host without slowing unrelated hosts.
    pub fn record_rate_limit(&self, host: &str, retry_after: Option<Duration>) {
        let host_key = host.to_ascii_lowercase();
        let state = self.host_state(&host_key);
        let mut pacing = state.pacing.lock().expect("pacing poisoned");
        pacing.consecutive_ok = 0;
        let step = retry_after
            .map(|d| (d / 4).clamp(Duration::from_millis(250), MAX_ADAPTIVE_INTERVAL))
            .unwrap_or_else(|| {
                if pacing.extra_interval.is_zero() {
                    Duration::from_millis(500)
                } else {
                    (pacing.extra_interval * 2).min(MAX_ADAPTIVE_INTERVAL)
                }
            });
        pacing.extra_interval = pacing.extra_interval.max(step).min(MAX_ADAPTIVE_INTERVAL);
    }

    /// Inspect current adaptive extra spacing for a host (for tests & telemetry).
    pub fn adaptive_backoff(&self, host: &str) -> Duration {
        let host_key = host.to_ascii_lowercase();
        let hosts = self.hosts.lock().expect("rate limiter map poisoned");
        hosts
            .get(&host_key)
            .map(|s| s.pacing.lock().expect("pacing poisoned").extra_interval)
            .unwrap_or(Duration::ZERO)
    }

    pub fn block_host(&self, host: &str, cooldown: Duration, reason: &str) {
        let host_key = host.to_ascii_lowercase();
        let state = self.host_state(&host_key);
        let mut guard = state.cooldown.lock().expect("cooldown poisoned");
        let until = Instant::now() + cooldown;
        if guard.until.map(|existing| until > existing).unwrap_or(true) {
            guard.until = Some(until);
            guard.reason = reason.to_string();
        }
    }

    pub fn cooldown_remaining(&self, host: &str) -> Option<Duration> {
        let host_key = host.to_ascii_lowercase();
        let hosts = self.hosts.lock().expect("rate limiter map poisoned");
        let state = hosts.get(&host_key)?;
        let guard = state.cooldown.lock().expect("cooldown poisoned");
        guard
            .until
            .and_then(|until| until.checked_duration_since(Instant::now()))
    }

    pub fn unblock_host(&self, host: &str) -> bool {
        let host_key = host.to_ascii_lowercase();
        let hosts = self.hosts.lock().expect("rate limiter map poisoned");
        let Some(state) = hosts.get(&host_key) else {
            return false;
        };
        let mut guard = state.cooldown.lock().expect("cooldown poisoned");
        let was_blocked = guard.until.take().is_some();
        guard.reason.clear();
        state
            .pacing
            .lock()
            .expect("pacing poisoned")
            .consecutive_blocks = 0;
        was_blocked
    }

    pub fn clear_all_cooldowns(&self) -> Vec<String> {
        let hosts = self.hosts.lock().expect("rate limiter map poisoned");
        let mut cleared = Vec::new();
        for (host, state) in hosts.iter() {
            let mut guard = state.cooldown.lock().expect("cooldown poisoned");
            if guard.until.take().is_some() {
                guard.reason.clear();
                cleared.push(host.clone());
            }
        }
        cleared
    }

    pub fn active_cooldowns(&self) -> Vec<(String, Duration, String)> {
        let hosts = self.hosts.lock().expect("rate limiter map poisoned");
        let now = Instant::now();
        let mut active = Vec::new();
        for (host, state) in hosts.iter() {
            let guard = state.cooldown.lock().expect("cooldown poisoned");
            if let Some(until) = guard.until {
                if let Some(rem) = until.checked_duration_since(now) {
                    active.push((host.clone(), rem, guard.reason.clone()));
                }
            }
        }
        active.sort_by(|a, b| a.0.cmp(&b.0));
        active
    }
}

fn is_fast_bulk_oa_host(host: &str) -> bool {
    matches!(
        host,
        "api.openalex.org"
            | "api.crossref.org"
            | "api.unpaywall.org"
            | "export.arxiv.org"
            | "api.biorxiv.org"
            | "api.medrxiv.org"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_cooldown_block_and_unblock() {
        let limiter = RateLimiters::new(4, 2, Duration::from_millis(1));
        limiter.block_host(
            "onlinelibrary.wiley.com",
            Duration::from_secs(60),
            "403 challenge",
        );
        assert!(limiter
            .cooldown_remaining("onlinelibrary.wiley.com")
            .is_some());
        assert_eq!(limiter.active_cooldowns().len(), 1);
        assert!(limiter.unblock_host("onlinelibrary.wiley.com"));
        assert!(limiter
            .cooldown_remaining("onlinelibrary.wiley.com")
            .is_none());
        assert!(limiter.active_cooldowns().is_empty());
    }

    #[tokio::test]
    async fn loopback_skips_static_150ms_sleep() {
        let limiter = RateLimiters::new(8, 2, Duration::from_millis(150));
        let started = Instant::now();
        for _ in 0..5 {
            let _p = limiter.acquire("127.0.0.1").await.unwrap();
        }
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "loopback should not sleep 150ms per request, elapsed={:?}",
            started.elapsed()
        );
    }

    #[test]
    fn adaptive_backoff_is_host_scoped_and_decays_on_success() {
        let limiter = RateLimiters::new(8, 2, Duration::from_millis(150));
        limiter.record_rate_limit("api.elsevier.com", None);
        assert!(limiter.adaptive_backoff("api.elsevier.com") >= Duration::from_millis(500));
        assert_eq!(
            limiter.adaptive_backoff("link.springer.com"),
            Duration::ZERO
        );

        for _ in 0..18 {
            limiter.record_success("api.elsevier.com");
        }
        assert!(
            limiter.adaptive_backoff("api.elsevier.com") < Duration::from_millis(200),
            "adaptive backoff must decay after successes"
        );
    }

    #[test]
    fn batch_circuit_breaker_trips_only_blocked_host() {
        let limiter = RateLimiters::new(8, 2, Duration::from_millis(10));
        assert!(!limiter.record_host_block("pubs.acs.org", "429"));
        assert!(!limiter.record_host_block("pubs.acs.org", "429"));
        assert!(limiter.record_host_block("pubs.acs.org", "429"));
        assert!(limiter.cooldown_remaining("pubs.acs.org").is_some());
        assert!(limiter.cooldown_remaining("link.springer.com").is_none());
    }
}
