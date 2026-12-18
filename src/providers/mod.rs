pub mod europepmc;
pub mod ncbi_pmc;
pub mod openalex;
pub mod preprints;
pub mod publishers;
pub mod tdm;
pub mod unpaywall;

use crate::error::{FetchError, Result};
use std::time::Duration;

pub(crate) async fn get_json(
    client: &reqwest::Client,
    limiter: &std::sync::Arc<crate::ratelimit::RateLimiters>,
    host: &str,
    url: &str,
    bearer: Option<&str>,
    provider: &str,
) -> Result<Option<serde_json::Value>> {
    let _permit = limiter.acquire(host).await?;
    get_json_impl(client, limiter, host, url, bearer, provider).await
}

pub(crate) async fn get_json_with_interval(
    client: &reqwest::Client,
    limiter: &std::sync::Arc<crate::ratelimit::RateLimiters>,
    host: &str,
    interval: Duration,
    url: &str,
    bearer: Option<&str>,
    provider: &str,
) -> Result<Option<serde_json::Value>> {
    let _permit = limiter.acquire_with_interval(host, interval).await?;
    get_json_impl(client, limiter, host, url, bearer, provider).await
}

async fn get_json_impl(
    client: &reqwest::Client,
    limiter: &std::sync::Arc<crate::ratelimit::RateLimiters>,
    host: &str,
    url: &str,
    bearer: Option<&str>,
    provider: &str,
) -> Result<Option<serde_json::Value>> {
    let mut req = client.get(url);
    if let Some(key) = bearer {
        req = req.header(reqwest::header::AUTHORIZATION, format!("Bearer {key}"));
    }
    let redacted = crate::http::redact_url(url);
    let resp = req.send().await.map_err(|error| {
        FetchError::Provider(format!(
            "{provider} request failed for {redacted}: {}",
            error.without_url()
        ))
    })?;
    let status = resp.status();
    if status.is_client_error() {
        if status.as_u16() == 404 {
            return Ok(None);
        }
        if status.as_u16() == 429 {
            let secs = retry_after_secs(&resp, 60);
            limiter.block_host(host, Duration::from_secs(secs), "HTTP 429");
            return Err(FetchError::RateLimited(host.to_string()));
        }
        return Err(FetchError::Provider(format!(
            "{provider} returned HTTP {status} for {redacted}"
        )));
    }
    if !status.is_success() {
        return Err(FetchError::Provider(format!(
            "{provider} returned HTTP {status} for {redacted}"
        )));
    }
    let json: serde_json::Value = resp.json().await.map_err(|_| {
        FetchError::Provider(format!("{provider} returned invalid JSON for {redacted}"))
    })?;
    Ok(Some(json))
}

/// Retry-After in seconds, clamped to 1..=3600, defaulting when absent or unparseable.
pub(crate) fn retry_after_secs(resp: &reqwest::Response, default: u64) -> u64 {
    let secs = resp
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(default);
    secs.clamp(1, 3600)
}

/// Absolute http(s) URL, or None if unparseable.
pub(crate) fn parse_url(s: &str) -> Option<url::Url> {
    let u = url::Url::parse(s).ok()?;
    (u.scheme() == "https" || u.scheme() == "http").then_some(u)
}

pub(crate) fn parse_version(v: &serde_json::Value) -> Option<crate::domain::Version> {
    use crate::domain::Version;
    match v.as_str()?.to_ascii_lowercase().as_str() {
        s if s.contains("published") => Some(Version::Published),
        s if s.contains("accepted") => Some(Version::Accepted),
        s if s.contains("preprint") || s.contains("submitted") => Some(Version::Preprint),
        _ => None,
    }
}
