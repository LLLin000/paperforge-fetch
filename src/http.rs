//! Shared HTTP client construction and URL redaction helpers.

use crate::config::Config;
use crate::error::{FetchError, Result};
use sha2::Digest;
use reqwest::redirect::Policy;
use std::sync::Arc;
use std::time::Duration;

fn base_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .user_agent(format!("paperforge-fetch/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(60))
        .pool_max_idle_per_host(16)
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(30))
        .http2_adaptive_window(true)
        .redirect(Policy::limited(10))
}

fn apply_network_options(mut builder: reqwest::ClientBuilder, config: &Config) -> Result<reqwest::ClientBuilder> {
    if let Some(proxy_url) = config.network_proxy.as_deref() {
        let proxy = reqwest::Proxy::all(proxy_url)
            .map_err(|e| FetchError::Config(format!("invalid network_proxy: {e}")))?;
        builder = builder.proxy(proxy);
    }
    if config.accept_invalid_certs {
        builder = builder.danger_accept_invalid_certs(true);
    }
    Ok(builder)
}

pub fn build_client() -> Result<reqwest::Client> {
    base_builder()
        .cookie_store(true)
        .build()
        .map_err(FetchError::Http)
}

/// Build a client honoring the optional user-configured campus/egress proxy.
/// No proxy rotation is performed; leave `PAPERFORGE_FETCH_NETWORK_PROXY` unset
/// when direct campus-IP entitlement is desired.
pub fn build_client_with_config(config: &Config) -> Result<reqwest::Client> {
    apply_network_options(base_builder(), config)?
        .cookie_store(true)
        .build()
        .map_err(FetchError::Http)
}

/// Build the shared downloader client backed by an external cookie jar so
/// persistent browser/vault sessions and redirect cookies stay in sync.
pub fn build_client_with_jar(jar: Arc<reqwest::cookie::Jar>) -> Result<reqwest::Client> {
    base_builder()
        .cookie_provider(jar)
        .build()
        .map_err(FetchError::Http)
}

pub fn build_client_with_jar_config(
    jar: Arc<reqwest::cookie::Jar>,
    config: &Config,
) -> Result<reqwest::Client> {
    apply_network_options(base_builder(), config)?
        .cookie_provider(jar)
        .build()
        .map_err(FetchError::Http)
}

/// Client that never forwards credentials across redirects; the caller follows
/// a redirect with a fresh unauthenticated client.
pub fn build_no_redirect_client() -> Result<reqwest::Client> {
    base_builder()
        .redirect(Policy::none())
        .build()
        .map_err(FetchError::Http)
}

pub fn build_no_redirect_client_with_config(config: &Config) -> Result<reqwest::Client> {
    apply_network_options(base_builder(), config)?
        .redirect(Policy::none())
        .build()
        .map_err(FetchError::Http)
}

/// True for loopback/local hosts where artificial network pacing should not be applied.
pub fn is_loopback_host(host: &str) -> bool {
    let lower = host.trim().to_ascii_lowercase();
    lower == "localhost" || lower == "127.0.0.1" || lower == "::1" || lower == "[::1]"
}

/// Best-effort non-blocking TLS/HTTP2 pool pre-warming for high-frequency OA
/// metadata hosts (e.g. OpenAlex, Crossref). Never retries or blocks callers.
pub fn prewarm_hosts(client: reqwest::Client, urls: Vec<String>) {
    tokio::spawn(async move {
        for url in urls {
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                client.head(&url).send(),
            )
            .await;
        }
    });
}

/// PMC's direct PDF responses use a proof-of-work interstitial HTML page
/// ("Preparing to download ..."). Treat it as an expected blocked-PDF response,
/// not as a WAF/CAPTCHA challenge that should cool down the whole host.
pub fn is_pmc_pow_page(bytes: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(8192)]).to_ascii_lowercase();
    head.contains("preparing to download")
        && (head.contains("pow_challenge")
            || head.contains("cloudpmc-viewer-pow")
            || head.contains("pow_cookie_name"))
}

fn quoted_assignment(text: &str, key: &str) -> Option<String> {
    let idx = text.find(key)?;
    let rest = &text[idx + key.len()..];
    let eq = rest.find('=')?;
    let after = &rest[eq + 1..];
    let start = after.find('"')?;
    let value = &after[start + 1..];
    let end = value.find('"')?;
    Some(value[..end].to_string())
}

/// Solve PMC's downloadable-PDF proof-of-work interstitial the same way the
/// browser script does: find `nonce` such that `SHA256(challenge + nonce)`
/// starts with `difficulty` zero hex digits, then return the cookie
/// `name=challenge,nonce`. This is a client-side rate limiter, not a CAPTCHA.
pub fn solve_pmc_pow_cookie(html: &[u8]) -> Option<(String, String)> {
    let text = String::from_utf8_lossy(&html[..html.len().min(16 * 1024)]);
    if !is_pmc_pow_page(html) {
        return None;
    }
    let challenge = quoted_assignment(&text, "POW_CHALLENGE")?;
    let difficulty = quoted_assignment(&text, "POW_DIFFICULTY")
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(4);
    if challenge.is_empty() || challenge.len() > 512 || difficulty > 6 {
        return None;
    }
    let cookie_name = quoted_assignment(&text, "POW_COOKIE_NAME")
        .unwrap_or_else(|| "cloudpmc-viewer-pow".to_string());
    let cookie_path = quoted_assignment(&text, "POW_COOKIE_PATH").unwrap_or_else(|| "/".to_string());
    let valid_name = !cookie_name.is_empty()
        && cookie_name.len() <= 64
        && cookie_name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    let valid_path = cookie_path.starts_with('/')
        && cookie_path.len() <= 128
        && !cookie_path.bytes().any(|b| b.is_ascii_control() || b == b';');
    if !valid_name || !valid_path {
        return None;
    }
    let prefix = "0".repeat(difficulty);
    let max_nonce: u64 = 5_000_000;
    let mut found = None;
    for nonce in 0..max_nonce {
        let candidate = format!("{challenge}{nonce}");
        let digest = sha2::Sha256::digest(candidate.as_bytes());
        let hex = hex::encode(digest);
        if hex.starts_with(&prefix) {
            found = Some(nonce);
            break;
        }
    }
    let nonce = found?;
    Some((
        cookie_name,
        format!(
            "{challenge},{nonce}; Path={cookie_path}; Secure"
        ),
    ))
}

/// Human-readable reqwest error with the request URL removed and source
/// chain preserved (e.g. TLS EOF / DNS / connection reset).
pub fn describe_reqwest_error(error: reqwest::Error) -> String {
    let stripped = error.without_url();
    let mut out = stripped.to_string();
    let mut source = std::error::Error::source(&stripped);
    while let Some(cause) = source {
        let text = cause.to_string();
        if !text.is_empty() && !out.contains(&text) {
            out.push_str(": ");
            out.push_str(&text);
        }
        source = cause.source();
    }
    out
}

/// Detect TLS handshake EOF / abrupt TLS close errors (e.g. SAGE campus egress).
pub fn is_tls_handshake_eof(error_desc: &str) -> bool {
    let lower = error_desc.to_ascii_lowercase();
    lower.contains("eof during handshake")
        || lower.contains("unexpected eof")
        || (lower.contains("tls") && lower.contains("eof"))
        || (lower.contains("handshake") && (lower.contains("reset") || lower.contains("closed")))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PdfExtraction {
    pub url: Option<String>,
    pub filtered_templates: Vec<String>,
}

pub fn host_from_url(url: &str) -> Option<String> {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
}

/// Extract a likely PDF URL from an HTML landing page (meta citation_pdf_url,
/// PDF link rel, or an anchor/iframe/embed pointing at a PDF). Resolution is
/// relative to `base_url`; non-http(s) and non-PDF-looking anchors are ignored.
pub fn extract_pdf_url_from_html(html: &str, base_url: &str) -> Option<String> {
    extract_pdf_url_with_telemetry(html, base_url).url
}

/// Same as `extract_pdf_url_from_html`, also reporting any generic publisher
/// template PDFs (e.g. LWW `Author-Document.pdf`) that were filtered out so
/// callers can emit accurate unexpected-event telemetry.
pub fn extract_pdf_url_with_telemetry(html: &str, base_url: &str) -> PdfExtraction {
    let mut out = PdfExtraction::default();
    let doc = scraper::Html::parse_document(html);
    let Ok(base) = url::Url::parse(base_url) else {
        return out;
    };

    if let Ok(sel) = scraper::Selector::parse("meta[name=\"citation_pdf_url\"]") {
        if let Some(el) = doc.select(&sel).next() {
            if let Some(raw) = el.value().attr("content") {
                if is_generic_template_pdf(raw) {
                    out.filtered_templates.push(redact_url(raw));
                } else if let Some(url) =
                    resolve_pdf_candidate(&base, raw, false).filter(|u| u != base_url)
                {
                    out.url = Some(url);
                    return out;
                }
            }
        }
    }

    if let Ok(sel) = scraper::Selector::parse("link[type=\"application/pdf\"]") {
        if let Some(el) = doc.select(&sel).next() {
            if let Some(raw) = el.value().attr("href") {
                if is_generic_template_pdf(raw) {
                    out.filtered_templates.push(redact_url(raw));
                } else if let Some(url) =
                    resolve_pdf_candidate(&base, raw, false).filter(|u| u != base_url)
                {
                    out.url = Some(url);
                    return out;
                }
            }
        }
    }

    // Prefer an explicit "Download PDF" / PDF-labelled anchor; publisher
    // templates (LWW / Wolters Kluwer / Ovid) often contain unrelated
    // Author-Document.pdf permission links first.
    if let Ok(sel) = scraper::Selector::parse("a[href]") {
        for el in doc.select(&sel) {
            let text = el.text().collect::<String>().to_ascii_lowercase();
            let label = text.trim();
            let title_attr = el
                .value()
                .attr("title")
                .or_else(|| el.value().attr("aria-label"))
                .unwrap_or("")
                .to_ascii_lowercase();
            let combined_label = if title_attr.is_empty() {
                label.to_string()
            } else {
                format!("{label} {title_attr}")
            };
            let labelled_pdf = label == "pdf"
                || combined_label.contains("download pdf")
                || combined_label.contains("view pdf")
                || combined_label.contains("full text pdf")
                || combined_label.contains("article pdf")
                || combined_label.contains("get pdf");
            let Some(raw) = el.value().attr("href") else {
                continue;
            };
            if is_generic_template_pdf(raw) {
                out.filtered_templates.push(redact_url(raw));
                continue;
            }
            let raw_lower = raw.to_ascii_lowercase();
            let is_cn_magtech_pdf = raw_lower.contains("downloadarticlefile.do")
                && raw_lower.contains("attachtype=pdf");
            if !labelled_pdf
                && !is_cn_magtech_pdf
                && !raw_lower.contains("/pdf/")
                && !raw_lower.contains("pdfdirect")
            {
                continue;
            }
            if let Some(url) = resolve_pdf_candidate(&base, raw, !labelled_pdf && !is_cn_magtech_pdf)
                .filter(|u| u != base_url)
            {
                out.url = Some(url);
                return out;
            }
        }
    }

    for selector in ["a[href]", "iframe[src]", "embed[src]"] {
        let Ok(sel) = scraper::Selector::parse(selector) else {
            continue;
        };
        for el in doc.select(&sel) {
            let attr = if selector.contains("href") {
                "href"
            } else {
                "src"
            };
            if let Some(raw) = el.value().attr(attr) {
                if is_generic_template_pdf(raw) {
                    out.filtered_templates.push(redact_url(raw));
                    continue;
                }
                if let Some(url) = resolve_pdf_candidate(&base, raw, true).filter(|u| u != base_url)
                {
                    out.url = Some(url);
                    return out;
                }
            }
        }
    }

    // Repository platforms (DSpace/EPrints/figshare-like) often expose a
    // bitstream download endpoint that does not end in `.pdf`.
    if let Some(url) = scan_bitstream_urls(html, &base, base_url) {
        out.url = Some(url);
        return out;
    }

    // Publisher pages sometimes embed the PDF URL in inline JS/data
    // attributes (`&file=//cdn....pdf`, `url: "https://....pdf"`).
    // Scan raw HTML for PDF-looking tokens and resolve the first non-template one.
    if let Some(url) = scan_script_pdf_urls(html, &base, base_url, &mut out.filtered_templates) {
        out.url = Some(url);
    }
    out
}

fn scan_bitstream_urls(html: &str, base: &url::Url, base_raw: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let bytes = html.as_bytes();
    for marker in [
        "/bitstreams/",
        "/bitstream/",
        "/server/api/core/bitstreams/",
    ] {
        let mut search_from = 0usize;
        while let Some(rel) = lower[search_from..].find(marker) {
            let start_marker = search_from + rel;
            let mut start = start_marker;
            while start > 0 {
                let c = bytes[start - 1];
                if c.is_ascii_whitespace()
                    || matches!(
                        c,
                        b'"' | b'\''
                            | b'<'
                            | b'>'
                            | b'('
                            | b')'
                            | b'['
                            | b']'
                            | b'{'
                            | b'}'
                            | b','
                            | b';'
                    )
                {
                    break;
                }
                start -= 1;
            }
            let mut end = start_marker + marker.len();
            while end < bytes.len() {
                let c = bytes[end];
                if c.is_ascii_whitespace()
                    || matches!(
                        c,
                        b'"' | b'\''
                            | b'<'
                            | b'>'
                            | b'('
                            | b')'
                            | b'['
                            | b']'
                            | b'{'
                            | b'}'
                            | b','
                            | b'|'
                    )
                {
                    break;
                }
                end += 1;
            }
            let mut token = &html[start..end];
            if let Some(eq) = token.find('=') {
                if !token[..eq].contains("://") {
                    token = &token[eq + 1..];
                }
            }
            let token = token
                .trim_matches(|c: char| c == '"' || c == '\'' || c == ')' || c == ';' || c == ',')
                .replace("&amp;", "&");
            let lower_token = token.to_ascii_lowercase();
            if lower_token.contains("/download")
                || lower_token.contains(".pdf")
                || lower_token.contains("/content")
            {
                if let Some(url) = resolve_pdf_candidate(base, &token, false) {
                    if url != base_raw {
                        return Some(url);
                    }
                }
            }
            search_from = start_marker + marker.len();
            if search_from >= lower.len() {
                break;
            }
        }
    }
    None
}

fn scan_script_pdf_urls(
    html: &str,
    base: &url::Url,
    base_raw: &str,
    filtered_templates: &mut Vec<String>,
) -> Option<String> {
    const EXT: &str = ".pdf";
    let lower = html.to_ascii_lowercase();
    let bytes = html.as_bytes();
    let mut first_relative: Option<String> = None;
    let mut search_from = 0usize;
    while let Some(rel) = lower[search_from..].find(EXT) {
        let ext_start = search_from + rel;
        let ext_end = ext_start + EXT.len();
        let mut start = ext_start;
        while start > 0 {
            let c = bytes[start - 1];
            if c.is_ascii_whitespace()
                || matches!(
                    c,
                    b'"' | b'\''
                        | b'<'
                        | b'>'
                        | b'('
                        | b')'
                        | b'['
                        | b']'
                        | b'{'
                        | b'}'
                        | b','
                        | b';'
                )
            {
                break;
            }
            start -= 1;
        }
        let mut end = ext_end;
        while end < bytes.len() {
            let c = bytes[end];
            if c.is_ascii_whitespace()
                || matches!(
                    c,
                    b'"' | b'\''
                        | b'<'
                        | b'>'
                        | b'('
                        | b')'
                        | b'['
                        | b']'
                        | b'{'
                        | b'}'
                        | b','
                        | b'|'
                )
            {
                break;
            }
            end += 1;
        }
        let mut token = &html[start..end];
        // Strip a leading JS/query assignment such as `&file=` or `url=`.
        if let Some(eq) = token.find('=') {
            if !token[..eq].contains("://") {
                token = &token[eq + 1..];
            }
        }
        let token = token
            .trim_matches(|c: char| c == '"' || c == '\'' || c == ')' || c == ';' || c == ',')
            .replace("&amp;", "&");
        if !token.is_empty() {
            if is_generic_template_pdf(&token) {
                filtered_templates.push(redact_url(&token));
                search_from = ext_end;
                continue;
            }
            let absolute = token.starts_with("http://")
                || token.starts_with("https://")
                || token.starts_with("//");
            if let Some(url) = resolve_pdf_candidate(base, &token, false) {
                if url == base_raw {
                    search_from = ext_end;
                    continue;
                }
                if absolute {
                    return Some(url);
                }
                if first_relative.is_none() {
                    first_relative = Some(url);
                }
            }
        }
        search_from = ext_end;
        if search_from >= lower.len() {
            break;
        }
    }
    first_relative
}

/// Extract supplementary material (SI) links from an article landing page so
/// callers can optionally download SI files inside the same entitled session.
pub fn extract_supplementary_urls(html: &str, base_url: &str) -> Vec<String> {
    let doc = scraper::Html::parse_document(html);
    let Ok(base) = url::Url::parse(base_url) else {
        return Vec::new();
    };
    let Ok(sel) = scraper::Selector::parse("a[href]") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for el in doc.select(&sel) {
        let Some(raw) = el.value().attr("href") else {
            continue;
        };
        if is_generic_template_pdf(raw) {
            continue;
        }
        let text = el.text().collect::<String>().to_ascii_lowercase();
        let raw_lower = raw.to_ascii_lowercase();
        let is_si = text.contains("supplement")
            || text.contains("supporting information")
            || text.contains("additional file")
            || raw_lower.contains("supplement")
            || raw_lower.contains("supp_")
            || raw_lower.contains("suppl")
            || raw_lower.contains("moesm");
        if !is_si {
            continue;
        }
        if let Ok(joined) = base.join(raw.trim()) {
            if matches!(joined.scheme(), "http" | "https") {
                let s = joined.to_string();
                if s != base_url && seen.insert(s.clone()) {
                    out.push(s);
                }
            }
        }
        if out.len() >= 10 {
            break;
        }
    }
    out
}

/// Detect CNKI `.caj` responses (must keep `.caj` extension, NEVER rename to `.pdf`).
pub fn looks_like_caj(url: &str, content_disposition: Option<&str>, bytes: &[u8]) -> bool {
    let u = url.to_ascii_lowercase();
    if u.contains(".caj") || u.contains("dflag=cajdown") {
        return true;
    }
    if content_disposition
        .is_some_and(|cd| cd.to_ascii_lowercase().contains(".caj"))
    {
        return true;
    }
    bytes.starts_with(b"CAJ\0") || bytes.starts_with(b"HN\0")
}

pub fn is_generic_template_pdf(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    lower.contains("author-document.pdf")
        || lower.contains("author_document.pdf")
        || lower.contains("author_permissions")
        || lower.contains("author-permissions")
        || lower.contains("copyright-transfer")
        || lower.contains("copyright_transfer")
        || lower.contains("instructions-for-authors")
        || lower.contains("instructions_for_authors")
        || lower.contains("permission-request")
        || lower.contains("reprint-order")
        || lower.contains("license-to-publish")
}

fn looks_like_pdf_location(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    lower.contains(".pdf")
        || lower.contains("/pdf/")
        || lower.contains("/pdf?")
        || lower.ends_with("/pdf")
}

fn resolve_pdf_candidate(base: &url::Url, raw: &str, require_pdf_like: bool) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('#')
        || trimmed.to_ascii_lowercase().starts_with("javascript:")
    {
        return None;
    }
    if require_pdf_like && !looks_like_pdf_location(trimmed) {
        return None;
    }
    let joined = base.join(trimmed).ok()?;
    if joined.host_str() == Some("localhost") {
        return None;
    }
    matches!(joined.scheme(), "http" | "https").then_some(joined.to_string())
}

/// Never log API keys, tokens, or contact emails in URLs.
pub fn redact_url(raw: &str) -> String {
    match url::Url::parse(raw) {
        Ok(mut u) => {
            let pairs: Vec<(String, String)> = u
                .query_pairs()
                .map(|(k, v)| {
                    let lower = k.to_ascii_lowercase();
                    let redacted = lower.contains("key")
                        || lower.contains("token")
                        || lower.contains("secret")
                        || lower.contains("email")
                        || lower.contains("mailto")
                        || lower.contains("password");
                    (
                        k.into_owned(),
                        if redacted {
                            "REDACTED".to_string()
                        } else {
                            v.into_owned()
                        },
                    )
                })
                .collect();
            u.set_query(None);
            if !pairs.is_empty() {
                let mut q = u.query_pairs_mut();
                for (k, v) in pairs {
                    q.append_pair(&k, &v);
                }
            }
            let s = u.to_string();
            if s.len() > 300 {
                format!("{}...", &s[..300])
            } else {
                s
            }
        }
        Err(_) => {
            if raw.len() > 300 {
                format!("{}...", &raw[..300])
            } else {
                raw.to_string()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_download_pdf_over_generic_author_template() {
        let html = r#"<html><body>
          <a href="https://cdn-tp2.mozu.com/16833-m1/cms/files/Author-Document.pdf">Author Permissions</a>
          <a href="https://example.org/jnls/sportsmedarthro/pdf/10.1097/jsa.0b013e3181a3d625~achilles-tendinopathy">Download PDF</a>
        </body></html>"#;
        assert_eq!(
            extract_pdf_url_from_html(html, "https://example.org/article").as_deref(),
            Some("https://example.org/jnls/sportsmedarthro/pdf/10.1097/jsa.0b013e3181a3d625~achilles-tendinopathy")
        );
    }

    #[test]
    fn extracts_citation_pdf_url_meta() {
        let html = r#"<html><head><meta name="citation_pdf_url" content="/content/paper.pdf"></head></html>"#;
        assert_eq!(
            extract_pdf_url_from_html(html, "https://example.org/article/1").as_deref(),
            Some("https://example.org/content/paper.pdf")
        );
    }

    #[test]
    fn extracts_link_alternate_pdf() {
        let html = r#"<html><head><link rel="alternate" type="application/pdf" href="https://cdn.example.org/p.pdf"></head></html>"#;
        assert_eq!(
            extract_pdf_url_from_html(html, "https://example.org/article").as_deref(),
            Some("https://cdn.example.org/p.pdf")
        );
    }

    #[test]
    fn ignores_non_pdf_anchor_and_extracts_pdf_anchor() {
        let html = r#"<html><body><a href="/about">About</a><a href="/files/fulltext.pdf?download=1">PDF</a></body></html>"#;
        assert_eq!(
            extract_pdf_url_from_html(html, "https://example.org/article").as_deref(),
            Some("https://example.org/files/fulltext.pdf?download=1")
        );
    }

    #[test]
    fn detects_pmc_pow_page_not_captcha() {
        let html = b"<html><title>Preparing to download ...</title><script>const POW_CHALLENGE = \"x\"; const POW_COOKIE_NAME = \"cloudpmc-viewer-pow\";</script></html>";
        assert!(is_pmc_pow_page(html));
        assert!(!is_pmc_pow_page(
            b"<html><title>Just a moment...</title></html>"
        ));
    }

    #[test]
    fn solves_pmc_pow_cookie_like_browser_script() {
        let html = br#"<html><title>Preparing to download ...</title>
<script>
const POW_CHALLENGE = "test-challenge";
const POW_DIFFICULTY = "2";
const POW_COOKIE_NAME = "cloudpmc-viewer-pow";
const POW_COOKIE_EXPIRATION = "0.208333";
const POW_COOKIE_PATH = "/";
</script></html>"#;
        let (name, cookie) = solve_pmc_pow_cookie(html).expect("solvable");
        assert_eq!(name, "cloudpmc-viewer-pow");
        assert!(cookie.ends_with("; Path=/; Secure"));
        let value = cookie.split(';').next().unwrap();
        let (challenge, nonce) = value.split_once(',').unwrap();
        assert_eq!(challenge, "test-challenge");
        let digest = hex::encode(sha2::Sha256::digest(
            format!("{challenge}{nonce}").as_bytes(),
        ));
        assert!(digest.starts_with("00"), "digest was {digest}");
    }

    #[test]
    fn refuses_excessive_pmc_pow_difficulty() {
        let html = b"<title>Preparing to download ...</title><script>const POW_CHALLENGE = \"x\"; const POW_DIFFICULTY = \"9\"; const POW_COOKIE_NAME = \"cloudpmc-viewer-pow\";</script>";
        assert!(solve_pmc_pow_cookie(html).is_none());
    }

    #[test]
    fn returns_none_when_no_pdf_link() {
        let html = r#"<html><body><a href="/about">About</a></body></html>"#;
        assert_eq!(
            extract_pdf_url_from_html(html, "https://example.org/article"),
            None
        );
    }

    #[test]
    fn records_filtered_template_pdf_in_telemetry() {
        let html = r#"<html><body>
          <a href="https://cdn-tp2.mozu.com/16833-m1/cms/files/Author-Document.pdf">Author Permissions</a>
          <a href="https://journals.lww.com/article/pdf/10.1097/jsa.1">Download PDF</a>
        </body></html>"#;
        let res = extract_pdf_url_with_telemetry(html, "https://journals.lww.com/article");
        assert_eq!(
            res.url.as_deref(),
            Some("https://journals.lww.com/article/pdf/10.1097/jsa.1")
        );
        assert_eq!(res.filtered_templates.len(), 1);
    }

    #[test]
    fn detects_tls_handshake_eof() {
        assert!(is_tls_handshake_eof(
            "error sending request: client error (Connect): unexpected EOF during handshake"
        ));
        assert!(!is_tls_handshake_eof("HTTP 404 Not Found"));
    }
}
