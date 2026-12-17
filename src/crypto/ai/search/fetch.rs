use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use reqwest::Client;

use super::web;

/// Hard ceiling on a page body before parsing (defends against multi-MB pages).
const MAX_OPEN_BODY_BYTES: usize = 2_000_000;
/// Minimum readable characters for a direct fetch to beat the reader fallback.
const MIN_DIRECT_CHARS: usize = 200;
const PAGE_CHALLENGE_MARKERS: &[&str] = &[
    "just a moment",
    "cf-challenge",
    "enable javascript",
    "checking your browser",
];

/// Jina Reader — free server-side page-to-text: `https://r.jina.ai/<url>`
/// returns clean markdown. No API key needed; their infra does the fetching,
/// so Cloudflare-protected sites work. Best-effort, rate-limited by them.
pub async fn jina_reader(client: &Client, url: &str, max_chars: usize) -> Option<String> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return None;
    }
    let reader_url = format!("https://r.jina.ai/{}", url);
    let resp = client
        .get(&reader_url)
        // Jina returns 403 for browser-like UAs from non-browser TLS clients;
        // a plain custom UA is accepted.
        .header("User-Agent", "cryptograph/1.0")
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let text = resp.text().await.ok()?;
    // Jina prepends metadata (Title/URL/Markdown). Keep everything; the
    // summarizer/relevance filter handles noise.
    if text.chars().count() < 200 {
        return None;
    }
    Some(
        crate::crypto::ai::search::tavily::clean_markdown_links(&strip_urls(&text))
            .chars()
            .take(max_chars)
            .collect(),
    )
}

/// Remove bare URLs (http/https/www) from extracted text — share-link junk,
/// percent-encoded bodies and image URLs are pure noise for the models.
pub fn strip_urls(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    loop {
        let Some(pos) = rest.find(|c: char| c == 'h' || c == 'w') else {
            out.push_str(rest);
            break;
        };
        let tail = &rest[pos..];
        let is_url = tail.starts_with("http://")
            || tail.starts_with("https://")
            || tail.starts_with("www.")
            || tail.starts_with("WWW.");
        if !is_url {
            // Keep everything up to and including this ordinary letter. The old
            // code pushed only the letter and dropped the prefix, so a page
            // containing "Highest Weekly Outflows" came back as "hws".
            out.push_str(&rest[..pos + 1]);
            rest = &tail[1..];
            continue;
        }
        out.push_str(&rest[..pos]);
        let end = tail
            .find(|c: char| {
                c.is_whitespace()
                    || c == ')'
                    || c == ']'
                    || c == '"'
                    || c == '\''
                    || c == '>'
                    || c == '<'
            })
            .unwrap_or(tail.len());
        rest = &tail[end..];
    }
    // Preserve the original whitespace/paragraph breaks; callers normalize
    // line by line where they need tight spacing.
    out
}

/// Fetch a web page and return its readable text (scripts/styles stripped,
/// tags removed, whitespace collapsed), capped at `max_chars`. Returns None on
/// any failure (non-HTML content, non-2xx, timeout, too little text) so the
/// caller can fall back to search snippets.
pub async fn fetch_page_text(client: &Client, url: &str, max_chars: usize) -> Option<String> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return None;
    }
    let resp = client
        .get(url)
        .header("User-Agent", web::USER_AGENT)
        .header("Accept", "text/html,application/xhtml+xml")
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_lowercase();
    if !content_type.is_empty() && !content_type.contains("html") && !content_type.contains("text/")
    {
        return None; // pdf, images, json — skip
    }
    let html = resp.text().await.ok()?;
    let (_, body) = web::html_to_text(&html);
    let text = crate::crypto::ai::search::tavily::clean_markdown_links(&strip_urls(&body));
    if text.chars().count() < 200 {
        return None; // too little content (login wall, JS-only page, 404 page)
    }
    Some(text.chars().take(max_chars).collect())
}

// --- Cached, relevance-filtered page opener ---------------------------------

const OPEN_CACHE_MAX: usize = 200;

struct CacheEntry {
    at: Instant,
    value: String,
}

static OPEN_CACHE: OnceLock<Mutex<HashMap<String, CacheEntry>>> = OnceLock::new();

fn open_cache() -> &'static Mutex<HashMap<String, CacheEntry>> {
    OPEN_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn open_cache_key(url: &str, question: Option<&str>, timeout_secs: u64) -> String {
    format!(
        "open:{}:{}:{}",
        url.trim(),
        question.unwrap_or("").trim(),
        timeout_secs
    )
}

fn cache_get(key: &str, ttl_secs: u64) -> Option<String> {
    if ttl_secs == 0 {
        return None;
    }
    let mut guard = open_cache().lock().ok()?;
    let entry = guard.get(key)?;
    if entry.at.elapsed() < Duration::from_secs(ttl_secs) {
        Some(entry.value.clone())
    } else {
        guard.remove(key);
        None
    }
}

fn cache_put(key: String, value: String, ttl_secs: u64) {
    if ttl_secs == 0 {
        return;
    }
    let Ok(mut guard) = open_cache().lock() else {
        return;
    };
    let ttl = Duration::from_secs(ttl_secs);
    guard.retain(|_, entry| entry.at.elapsed() < ttl);
    if guard.len() >= OPEN_CACHE_MAX {
        if let Some(oldest) = guard
            .iter()
            .min_by_key(|(_, entry)| entry.at)
            .map(|(key, _)| key.clone())
        {
            guard.remove(&oldest);
        }
    }
    guard.insert(
        key,
        CacheEntry {
            at: Instant::now(),
            value,
        },
    );
}

/// Cache TTL for opened pages, from `SEARCH_OPEN_CACHE_TTL_SECS` (default 1h).
pub(crate) fn open_cache_ttl_secs() -> u64 {
    std::env::var("SEARCH_OPEN_CACHE_TTL_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(3600)
}

/// Default per-page fetch timeout, from `SEARCH_TIMEOUT_SECS` (default 15s,
/// clamped to 5..=30s).
pub(crate) fn search_timeout_secs() -> u64 {
    std::env::var("SEARCH_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(15)
        .clamp(5, 30)
}

fn is_challenge_page(text: &str) -> bool {
    let head: String = text.chars().take(4000).collect();
    PAGE_CHALLENGE_MARKERS
        .iter()
        .any(|marker| web::contains_ascii_ci(&head, marker))
}

fn title_from_reader(text: &str) -> String {
    for line in text.lines().take(8) {
        if let Some(rest) = line.strip_prefix("Title:") {
            let title = rest.trim();
            if !title.is_empty() {
                return title.to_string();
            }
        }
    }
    String::new()
}

async fn fetch_direct(client: &Client, url: &str, timeout_secs: u64) -> Option<(String, String)> {
    let resp = client
        .get(url)
        .header("User-Agent", web::USER_AGENT)
        .header(
            "Accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .header("Accept-Language", "en-US,en;q=0.9,ru;q=0.8")
        .timeout(Duration::from_secs(timeout_secs))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_lowercase();
    if !content_type.is_empty() && !content_type.contains("html") && !content_type.contains("text/")
    {
        return None; // pdf, images, json — skip
    }
    let bytes = resp.bytes().await.ok()?;
    let slice = if bytes.len() > MAX_OPEN_BODY_BYTES {
        &bytes[..MAX_OPEN_BODY_BYTES]
    } else {
        &bytes[..]
    };
    let raw = String::from_utf8_lossy(slice);
    let looks_html = content_type.contains("html")
        || web::contains_ascii_ci(&raw, "<html")
        || web::contains_ascii_ci(&raw, "<body");
    let (title, body) = if looks_html {
        let (title, body) = web::html_to_text(&raw);
        (title, body)
    } else {
        (String::new(), raw.into_owned())
    };
    let body = crate::crypto::ai::search::tavily::clean_markdown_links(&strip_urls(&body));
    Some((title, body.trim().to_string()))
}

/// Opens a page and returns a bounded, question-relevant text block:
/// `URL: ...\nTitle: ...\nContent:\n...`.
///
/// * Validates the URL (http(s) only, public hosts only).
/// * Caches successful results by url+question+timeout under the configured TTL.
/// * Fetches the page directly and through Jina Reader concurrently, preferring
///   clean direct content and falling back to the reader on JS walls/captchas.
/// * Keeps the paragraphs most relevant to `question` within `max_chars`.
pub async fn open_page(
    client: &Client,
    url: &str,
    question: Option<&str>,
    timeout_secs: u64,
    max_chars: usize,
    local_only: bool,
) -> Result<String, String> {
    let url = url.trim();
    web::validate_open_url(url)?;
    let timeout = timeout_secs.clamp(5, 30);
    let ttl = open_cache_ttl_secs();
    let cache_key = open_cache_key(url, question, timeout);
    if let Some(hit) = cache_get(&cache_key, ttl) {
        return Ok(hit);
    }

    let direct_fut = fetch_direct(client, url, timeout);
    let jina_fut = async {
        if local_only {
            None
        } else {
            jina_reader(client, url, max_chars.max(4000)).await
        }
    };
    let (direct, jina) = tokio::join!(direct_fut, jina_fut);

    let direct_ok = direct
        .as_ref()
        .map(|(_, body)| body.chars().count() >= MIN_DIRECT_CHARS && !is_challenge_page(body))
        .unwrap_or(false);
    let jina_ok = jina
        .as_ref()
        .map(|text| text.chars().count() >= MIN_DIRECT_CHARS && !is_challenge_page(text))
        .unwrap_or(false);

    let (title, content) = if direct_ok {
        direct.expect("direct_ok implies direct is Some")
    } else if jina_ok {
        let text = jina.expect("jina_ok implies jina is Some");
        (title_from_reader(&text), text)
    } else if let Some((title, body)) = direct {
        if !body.trim().is_empty() {
            (title, body)
        } else if let Some(text) = jina {
            (title_from_reader(&text), text)
        } else {
            return Err("page had no readable text".to_string());
        }
    } else if let Some(text) = jina {
        (title_from_reader(&text), text)
    } else {
        return Err("page fetch failed (direct and reader both unavailable)".to_string());
    };

    let header = format!(
        "URL: {}\nTitle: {}\nContent:\n",
        url,
        if title.is_empty() {
            "(no title)"
        } else {
            &title
        }
    );
    let content_trimmed = content.trim();
    let body = if content_trimmed.is_empty() {
        "(the page had no readable text)".to_string()
    } else {
        let budget = max_chars
            .saturating_sub(header.chars().count() + 64)
            .max(200);
        match question.map(str::trim).filter(|q| !q.is_empty()) {
            Some(q) if content_trimmed.chars().count() > budget => {
                web::select_relevant(content_trimmed, q, budget)
            }
            _ => web::clip(content_trimmed, budget),
        }
    };
    let out = format!("{header}{body}");
    let out = web::clip(&out, max_chars.max(200));
    cache_put(cache_key, out.clone(), ttl);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_letters_are_not_dropped() {
        // Regression: "Highest Weekly Outflows" used to collapse to "hws"
        // because only the matched h/w was kept.
        let text = "Bitcoin Price Forecast as BTC ETFs Record Highest Weekly Outflows Since June";
        assert_eq!(strip_urls(text), text);
    }

    #[test]
    fn urls_are_removed_and_surrounding_text_survives() {
        let text = "Title: BTC flows\nURL Source: https://example.com/a/b\nMarkdown Content:\nETF outflows hit $1.28B";
        let out = strip_urls(text);
        assert!(!out.contains("https://"), "out = {out}");
        assert!(out.contains("Title: BTC flows"), "out = {out}");
        assert!(out.contains("ETF outflows hit $1.28B"), "out = {out}");
    }

    #[test]
    fn markdown_links_keep_their_text_and_drop_the_target() {
        let out = strip_urls("see [this report](https://example.com/r) now");
        assert!(out.contains("this report"), "out = {out}");
        assert!(out.contains("now"), "out = {out}");
        assert!(!out.contains("example.com"), "out = {out}");
    }

    #[test]
    fn non_ascii_text_around_urls_is_preserved() {
        let out = strip_urls("рынок падает https://example.com/a и растёт");
        assert!(out.contains("рынок падает"), "out = {out}");
        assert!(out.contains("и растёт"), "out = {out}");
    }

    #[test]
    fn markdown_navigation_is_reduced_to_prose() {
        let raw = "* [News]() * [Bitcoin]() [![Image 5: Advertisement]() Awards]() \
                   [](javascript:void(0);) BTC price is $75K";
        let out = crate::crypto::ai::search::tavily::clean_markdown_links(&strip_urls(raw));
        assert!(out.contains("News"), "out = {out}");
        assert!(out.contains("BTC price is $75K"), "out = {out}");
        assert!(!out.contains("javascript:"), "out = {out}");
        assert!(!out.contains("!["), "out = {out}");
        assert!(!out.contains("Image 5"), "out = {out}");
    }

    #[test]
    fn cache_key_includes_question_and_timeout() {
        let a = open_cache_key("https://example.com/x", Some("btc price"), 10);
        let b = open_cache_key("https://example.com/x", Some("eth price"), 10);
        let c = open_cache_key("https://example.com/x", Some("btc price"), 20);
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_ne!(
            a,
            open_cache_key("https://example.com/y", Some("btc price"), 10)
        );
    }

    #[test]
    fn cache_disabled_when_ttl_zero() {
        let key = "open:https://ttl-test.example:q:5".to_string();
        cache_put(key.clone(), "value".to_string(), 0);
        assert!(cache_get(&key, 0).is_none());
        assert!(cache_get(&key, 3600).is_none());
    }

    #[test]
    fn cache_roundtrips_within_ttl() {
        let key = "open:https://cache-test.example:q:5".to_string();
        cache_put(key.clone(), "cached body".to_string(), 60);
        assert_eq!(cache_get(&key, 60).as_deref(), Some("cached body"));
        assert_eq!(cache_get(&key, 3600).as_deref(), Some("cached body"));
    }

    #[test]
    fn timeout_env_clamps_default() {
        let t = search_timeout_secs();
        assert!((5..=30).contains(&t));
    }

    #[test]
    fn reader_title_is_extracted() {
        let text = "Title: BTC rally\nURL Source: https://example.com\nMarkdown Content:\nhello";
        assert_eq!(title_from_reader(text), "BTC rally");
        assert_eq!(title_from_reader("no title here"), "");
    }

    #[test]
    fn challenge_detection_matches_markers() {
        assert!(is_challenge_page("Just a moment... please wait"));
        assert!(is_challenge_page("Checking your browser before accessing"));
        assert!(!is_challenge_page("Bitcoin rallied 5% today"));
    }

    #[tokio::test]
    async fn open_page_rejects_local_urls_before_network() {
        let client = Client::new();
        let err = open_page(&client, "http://localhost/admin", None, 5, 1000, true)
            .await
            .unwrap_err();
        assert!(err.contains("local host"), "err = {err}");
        let err = open_page(&client, "http://127.0.0.1/", None, 5, 1000, true)
            .await
            .unwrap_err();
        assert!(err.contains("non-public"), "err = {err}");
        let err = open_page(&client, "file:///etc/passwd", None, 5, 1000, true)
            .await
            .unwrap_err();
        assert!(err.contains("scheme"), "err = {err}");
        let err = open_page(
            &client,
            "https://user:pass@example.com/",
            None,
            5,
            1000,
            true,
        )
        .await
        .unwrap_err();
        assert!(err.contains("credentials"), "err = {err}");
    }
}
