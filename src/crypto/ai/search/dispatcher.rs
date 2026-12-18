use super::budget::BudgetManager;
use super::exa::exa_search;
use super::local::{jina_ddg_search, local_search};
use super::tavily::tavily_search;
use super::types::{SearchProvider, SearchResult};
use super::web::{
    bing_news_rss_search, bing_rss_search, brave_search_html, duckduckgo_html_search,
    google_news_rss_search, is_ru_domain_url,
};
use reqwest::Client;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Per-provider call caps for one user-facing search round. Brave and
/// DuckDuckGo are effectively unlimited per day, but every provider is still
/// hard-capped so a runaway loop can never hammer them.
const BRAVE_MAX_CALLS: u8 = 12;
const DUCKDUCKGO_MAX_CALLS: u8 = 12;
const BING_MAX_CALLS: u8 = 12;
const BING_NEWS_MAX_CALLS: u8 = 10;
const GOOGLE_NEWS_MAX_CALLS: u8 = 10;
const JINA_DDG_MAX_CALLS: u8 = 8;
const TAVILY_MAX_CALLS: u8 = 4;
const EXA_MAX_CALLS: u8 = 4;
const LOCAL_MAX_CALLS: u8 = 10;

const MAX_CACHE_ENTRIES: usize = 200;
const DEFAULT_CACHE_TTL_SECS: u64 = 300;
const DEFAULT_COOLDOWN_SECS: u64 = 180;

fn wants_more_results(query_lower: &str) -> bool {
    query_lower.contains("detail")
        || query_lower.contains("compare")
        || query_lower.contains("comparison")
        || query_lower.contains("full")
        || query_lower.contains("list")
        || query_lower.contains("all")
        || query_lower.contains("анализ")
        || query_lower.contains("сравн")
        || query_lower.contains("подробн")
        || query_lower.contains("все")
}

fn report_provider(
    provider_name: &str,
    clean_query: &str,
    res: &anyhow::Result<Vec<SearchResult>>,
) {
    // Per-provider usage stats: a provider counts as OK when it actually
    // returned results (it did the job), ERR when it failed or found nothing.
    match res {
        Ok(found) if !found.is_empty() => {
            super::super::metrics::record_search_success(provider_name);
        }
        _ => {
            super::super::metrics::record_search_error(provider_name);
        }
    }

    // Debug: show every web search the model triggers + what came back.
    if std::env::var("CRYPTOGRAPH_DEBUG_PROMPTS").unwrap_or_default() == "1" {
        match res {
            Ok(found) => {
                println!(
                    "\n🔎 WEB SEARCH [{provider_name}] query=\"{clean_query}\" -> {} results",
                    found.len()
                );
                for r in found.iter().take(5) {
                    let snippet: String = r.snippet.chars().take(140).collect();
                    println!("   • {} | {}\n     {}", r.title, r.url, snippet);
                }
            }
            Err(e) => println!(
                "\n🔎 WEB SEARCH [{provider_name}] query=\"{clean_query}\" FAILED: {}",
                e
            ),
        }
    }
}

/// Strips Russian TLD results from general web providers — the user wants
/// international market sources, and RU domains are heavy on stale mirrors.
fn keep_non_ru(items: Vec<SearchResult>) -> Vec<SearchResult> {
    items
        .into_iter()
        .filter(|r| !is_ru_domain_url(&r.url))
        .collect()
}

// --- Provider cooldowns ------------------------------------------------------

fn cooldown_secs() -> u64 {
    std::env::var("SEARCH_PROVIDER_COOLDOWN_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_COOLDOWN_SECS)
        .clamp(30, 900)
}

fn cooldowns() -> &'static Mutex<HashMap<&'static str, Instant>> {
    static COOLDOWNS: OnceLock<Mutex<HashMap<&'static str, Instant>>> = OnceLock::new();
    COOLDOWNS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cooldown_remaining(name: &'static str) -> Option<Duration> {
    let mut guard = cooldowns().lock().ok()?;
    let until = *guard.get(name)?;
    let now = Instant::now();
    if until > now {
        Some(until - now)
    } else {
        guard.remove(name);
        None
    }
}

fn mark_cooldown(name: &'static str) {
    if let Ok(mut guard) = cooldowns().lock() {
        guard.insert(name, Instant::now() + Duration::from_secs(cooldown_secs()));
    }
}

fn clear_cooldown(name: &'static str) {
    if let Ok(mut guard) = cooldowns().lock() {
        guard.remove(name);
    }
}

/// True when a provider error looks like throttling or a bot challenge, in
/// which case the provider is put on cooldown instead of being hammered.
fn is_block_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    [
        "429",
        "challenge",
        "anomaly",
        "captcha",
        "blocked",
        "http 202",
        "unusual traffic",
        "too many requests",
        "forbidden",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

async fn run_provider<F, Fut>(
    name: &'static str,
    provider: SearchProvider,
    limit: u8,
    budget: &BudgetManager,
    clean_query: &str,
    call: F,
) -> Option<anyhow::Result<Vec<SearchResult>>>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<Vec<SearchResult>>>,
{
    if let Some(remaining) = cooldown_remaining(name) {
        tracing::info!(
            "Search provider {} is on cooldown for {}s; skipping",
            name,
            remaining.as_secs()
        );
        return None;
    }
    if !budget.try_consume(provider, limit) {
        tracing::warn!("Search provider {} budget limit reached. Skipping.", name);
        return None;
    }
    let res = call().await;
    report_provider(name, clean_query, &res);
    match &res {
        Ok(found) if !found.is_empty() => clear_cooldown(name),
        Err(e) if is_block_error(&e.to_string()) => mark_cooldown(name),
        _ => {}
    }
    Some(res)
}

// --- Short-lived in-memory result cache --------------------------------------

struct CacheEntry {
    at: Instant,
    value: Vec<SearchResult>,
}

fn cache_ttl_secs() -> u64 {
    std::env::var("SEARCH_CACHE_TTL_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_CACHE_TTL_SECS)
        .clamp(0, 3600)
}

fn cache_store() -> &'static Mutex<HashMap<String, CacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<String, CacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cache_get(key: &str) -> Option<Vec<SearchResult>> {
    let ttl = cache_ttl_secs();
    if ttl == 0 {
        return None;
    }
    let mut guard = cache_store().lock().ok()?;
    let entry = guard.get(key)?;
    if entry.at.elapsed() < Duration::from_secs(ttl) {
        Some(entry.value.clone())
    } else {
        guard.remove(key);
        None
    }
}

fn cache_put(key: String, value: &[SearchResult]) {
    let ttl = cache_ttl_secs();
    if ttl == 0 || value.is_empty() {
        return;
    }
    let Ok(mut guard) = cache_store().lock() else {
        return;
    };
    if guard.len() >= MAX_CACHE_ENTRIES {
        let ttl = Duration::from_secs(ttl);
        guard.retain(|_, entry| entry.at.elapsed() < ttl);
        if guard.len() >= MAX_CACHE_ENTRIES {
            guard.clear();
        }
    }
    guard.insert(
        key,
        CacheEntry {
            at: Instant::now(),
            value: value.to_vec(),
        },
    );
}

/// Normalizes a URL into a dedupe key: lowercase scheme+host, no fragment,
/// no trailing slash, `utm_*` tracking params dropped.
pub fn normalize_url(url: &str) -> String {
    let trimmed = url.trim();
    let mut s = trimmed.to_string();
    if let Some(i) = s.find('#') {
        s.truncate(i);
    }
    let (scheme, rest) = match s.find("://") {
        Some(i) => (s[..i].to_ascii_lowercase(), s[i + 3..].to_string()),
        None => (String::new(), s),
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (rest[..i].to_string(), rest[i..].to_string()),
        None => (rest, String::new()),
    };
    let authority = authority.to_ascii_lowercase();
    let (base_path, query) = match path.find('?') {
        Some(i) => (path[..i].to_string(), Some(path[i + 1..].to_string())),
        None => (path, None),
    };
    let filtered_query = query
        .map(|q| {
            q.split('&')
                .filter(|p| !p.is_empty())
                .filter(|p| !p.to_ascii_lowercase().starts_with("utm_"))
                .collect::<Vec<_>>()
                .join("&")
        })
        .filter(|q| !q.is_empty());
    let mut out = if scheme.is_empty() {
        authority
    } else {
        format!("{scheme}://{authority}")
    };
    let mut path = base_path;
    while path.ends_with('/') {
        path.pop();
    }
    out.push_str(&path);
    if let Some(q) = filtered_query {
        out.push('?');
        out.push_str(&q);
    }
    out
}

/// Merges provider batches in priority order, deduping by normalized URL and
/// capping the total at `max`.
pub fn merge_search_results(batches: &[Vec<SearchResult>], max: usize) -> Vec<SearchResult> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<SearchResult> = Vec::new();
    for batch in batches {
        for item in batch {
            if out.len() >= max {
                return out;
            }
            let key = normalize_url(&item.url);
            if key.is_empty() {
                continue;
            }
            if seen.insert(key) {
                out.push(item.clone());
            }
        }
    }
    out
}

pub async fn search_dispatch(
    client: &Client,
    budget: &BudgetManager,
    query: &str,
    hint_local_only: bool,
) -> Vec<SearchResult> {
    let clean_query = query.trim();
    if clean_query.is_empty() {
        return Vec::new();
    }

    // Local-only is used by offline tests and as an explicit kill switch.
    let forced_local =
        hint_local_only || std::env::var("CRYPTOGRAPH_LOCAL_SEARCH").unwrap_or_default() == "1";

    let query_lower = clean_query.to_lowercase();
    let wants_more = wants_more_results(&query_lower);

    if forced_local {
        let count = if wants_more { 10 } else { 5 };
        if !budget.try_consume(SearchProvider::Local, LOCAL_MAX_CALLS) {
            tracing::warn!("Search provider Local budget limit reached. Skipping.");
            return Vec::new();
        }
        let res = local_search(client, clean_query, count).await;
        report_provider("Local", clean_query, &res);
        return match res {
            Ok(found) => merge_search_results(&[found], count),
            Err(e) => {
                tracing::warn!("Search provider Local failed: {:?}", e);
                Vec::new()
            }
        };
    }

    let cache_key = format!("{}|{}", query_lower, u8::from(wants_more));
    if let Some(cached) = cache_get(&cache_key) {
        return cached;
    }

    let count = if wants_more { 8 } else { 5 };
    let max_results = if wants_more { 10 } else { 8 };

    let tavily_key = std::env::var("TAVILY_API_KEY").unwrap_or_default();
    let exa_key = std::env::var("EXA_API_KEY").unwrap_or_default();

    // Primary providers run concurrently so latency is the slowest of them, not
    // their sum. Every branch still consumes budget and honors cooldowns.
    let brave_fut = run_provider(
        "Brave",
        SearchProvider::Brave,
        BRAVE_MAX_CALLS,
        budget,
        clean_query,
        || brave_search_html(client, clean_query, count),
    );
    let ddg_fut = run_provider(
        "DuckDuckGo",
        SearchProvider::DuckDuckGo,
        DUCKDUCKGO_MAX_CALLS,
        budget,
        clean_query,
        || duckduckgo_html_search(client, clean_query, count),
    );
    let bing_fut = run_provider(
        "Bing",
        SearchProvider::Bing,
        BING_MAX_CALLS,
        budget,
        clean_query,
        || bing_rss_search(client, clean_query, count),
    );
    let bing_news_fut = run_provider(
        "BingNews",
        SearchProvider::BingNews,
        BING_NEWS_MAX_CALLS,
        budget,
        clean_query,
        || bing_news_rss_search(client, clean_query, count),
    );
    let google_news_fut = run_provider(
        "GoogleNews",
        SearchProvider::GoogleNews,
        GOOGLE_NEWS_MAX_CALLS,
        budget,
        clean_query,
        || google_news_rss_search(client, clean_query, count),
    );
    let jina_ddg_fut = run_provider(
        "JinaDdg",
        SearchProvider::JinaDdg,
        JINA_DDG_MAX_CALLS,
        budget,
        clean_query,
        || jina_ddg_search(client, clean_query, count),
    );
    let tavily_fut = async {
        if tavily_key.is_empty() {
            return None;
        }
        run_provider(
            "Tavily",
            SearchProvider::Tavily,
            TAVILY_MAX_CALLS,
            budget,
            clean_query,
            || tavily_search(client, &tavily_key, clean_query, count),
        )
        .await
    };
    let exa_fut = async {
        if exa_key.is_empty() {
            return None;
        }
        run_provider(
            "Exa",
            SearchProvider::Exa,
            EXA_MAX_CALLS,
            budget,
            clean_query,
            || exa_search(client, &exa_key, clean_query, count),
        )
        .await
    };

    let (
        brave_res,
        ddg_res,
        bing_res,
        bing_news_res,
        google_news_res,
        jina_ddg_res,
        tavily_res,
        exa_res,
    ) = tokio::join!(
        brave_fut,
        ddg_fut,
        bing_fut,
        bing_news_fut,
        google_news_fut,
        jina_ddg_fut,
        tavily_fut,
        exa_fut
    );

    let mut batches: Vec<Vec<SearchResult>> = Vec::new();
    let primary: [(&str, Option<anyhow::Result<Vec<SearchResult>>>); 8] = [
        ("Brave", brave_res),
        ("DuckDuckGo", ddg_res),
        ("Bing", bing_res),
        ("BingNews", bing_news_res),
        ("GoogleNews", google_news_res),
        ("JinaDdg", jina_ddg_res),
        ("Tavily", tavily_res),
        ("Exa", exa_res),
    ];
    for (provider, res) in primary {
        match res {
            Some(Ok(found)) => {
                let found = keep_non_ru(found);
                if !found.is_empty() {
                    batches.push(found);
                }
            }
            Some(Err(e)) => tracing::warn!("Search provider {} failed: {:?}", provider, e),
            None => {}
        }
    }

    let mut results = merge_search_results(&batches, max_results);

    // Thin-result fallback: pay for the local aggregator only when the primary
    // providers came back nearly empty.
    if results.len() < 3 {
        if let Some(res) = run_provider(
            "Local",
            SearchProvider::Local,
            LOCAL_MAX_CALLS,
            budget,
            clean_query,
            || {
                let local_count = if wants_more { 10 } else { 5 };
                local_search(client, clean_query, local_count)
            },
        )
        .await
        {
            match res {
                Ok(found) => {
                    if !found.is_empty() {
                        batches.push(found);
                        results = merge_search_results(&batches, max_results);
                    }
                }
                Err(e) => tracing::warn!("Search provider Local failed: {:?}", e),
            }
        }
    }

    if !results.is_empty() {
        cache_put(cache_key, &results);
    }

    if results.len() < 5 {
        tracing::info!(
            "Search dispatch: query \"{}\" -> {} result(s) after the provider chain",
            clean_query,
            results.len()
        );
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(title: &str, url: &str) -> SearchResult {
        SearchResult {
            title: title.to_string(),
            url: url.to_string(),
            snippet: format!("snippet for {title}"),
            score: 0.5,
        }
    }

    #[test]
    fn normalize_url_lowercases_host_and_drops_noise() {
        assert_eq!(
            normalize_url("https://Example.COM/Path/?utm_source=x&id=1#frag"),
            "https://example.com/Path?id=1"
        );
        assert_eq!(
            normalize_url("http://example.com/a/"),
            "http://example.com/a"
        );
        assert_eq!(normalize_url("https://example.com"), "https://example.com");
        assert_eq!(
            normalize_url("https://example.com/?utm_medium=email"),
            "https://example.com"
        );
    }

    #[test]
    fn merge_dedupes_by_normalized_url_and_caps() {
        let brave = vec![
            hit("A", "https://example.com/a?utm_source=x"),
            hit("B", "https://example.com/b"),
        ];
        let ddg = vec![
            hit("A dup", "https://EXAMPLE.com/a/"),
            hit("C", "https://other.org/c"),
            hit("D", "https://other.org/d"),
        ];
        let merged = merge_search_results(&[brave, ddg], 3);
        assert_eq!(merged.len(), 3);
        let titles: Vec<&str> = merged.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(titles, vec!["A", "B", "C"]);
    }

    #[test]
    fn merge_preserves_priority_order() {
        let first = vec![hit("first", "https://a.com/1")];
        let second = vec![hit("second", "https://b.com/2")];
        let merged = merge_search_results(&[first, second], 10);
        assert_eq!(merged[0].title, "first");
        assert_eq!(merged[1].title, "second");
    }

    #[test]
    fn keep_non_ru_filters_russian_domains() {
        let items = vec![
            hit("ok", "https://coindesk.com/x"),
            hit("ru", "https://example.ru/x"),
            hit("sub", "https://news.ria.ru/x"),
        ];
        let out = keep_non_ru(items);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].title, "ok");
    }

    #[test]
    fn wants_more_detects_expansion_words() {
        assert!(wants_more_results("detailed comparison"));
        assert!(wants_more_results("подробный анализ"));
        assert!(!wants_more_results("btc price"));
    }

    #[test]
    fn is_block_error_detects_throttling_and_challenges() {
        assert!(is_block_error("Brave HTTP 429 Too Many Requests"));
        assert!(is_block_error("DuckDuckGo returned a bot challenge"));
        assert!(is_block_error("BingNews HTTP 202"));
        assert!(is_block_error("HTTP 403 Forbidden"));
        assert!(!is_block_error("error sending request for url"));
    }
}
