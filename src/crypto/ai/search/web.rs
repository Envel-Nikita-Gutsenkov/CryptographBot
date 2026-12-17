//! Search providers that speak HTML / RSS directly (Brave, DuckDuckGo HTML
//! and Bing RSS) plus the shared text, HTML and URL helpers used by the page
//! opener in `fetch.rs`.
//!
//! Every provider is hard-bounded: a short request timeout, a capped response
//! body, a result limit, and an ASCII-only bot-challenge sniff. Parsing is pure
//! and unit-tested with fixtures captured from the real pages.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::Result;
use regex_lite::Regex;
use reqwest::Client;

use super::types::SearchResult;

pub(crate) const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";
const DEFAULT_ACCEPT_LANGUAGE: &str = "en-US,en;q=0.9,ru;q=0.8";
const RU_ACCEPT_LANGUAGE: &str = "ru-RU,ru;q=0.9,en-US;q=0.7,en;q=0.6";
const ACCEPT: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";
/// Hard ceiling on a search response body before it is treated as truncated.
const MAX_SEARCH_BODY_BYTES: usize = 1_500_000;
const SEARCH_HTTP_TIMEOUT_SECS: u64 = 12;

// --- HTTP providers --------------------------------------------------------

fn accepts_russian(query: &str) -> bool {
    query
        .chars()
        .any(|c| ('\u{0400}'..='\u{04FF}').contains(&c))
}

async fn read_body_capped(resp: reqwest::Response, max_bytes: usize) -> Result<String, String> {
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("body read error: {e}"))?;
    let slice = if bytes.len() > max_bytes {
        &bytes[..max_bytes]
    } else {
        &bytes[..]
    };
    Ok(String::from_utf8_lossy(slice).into_owned())
}

fn search_headers(
    request: reqwest::RequestBuilder,
    accept_language: &str,
) -> reqwest::RequestBuilder {
    request
        .header("User-Agent", USER_AGENT)
        .header("Accept", ACCEPT)
        .header("Accept-Language", accept_language)
        .timeout(Duration::from_secs(SEARCH_HTTP_TIMEOUT_SECS))
}

/// Brave's public HTML search endpoint. Results are cloaked behind `/go/v1/`
/// tokens, so the parser rebuilds URLs from the visible `cite`.
pub async fn brave_search_html(
    client: &Client,
    query: &str,
    max_results: usize,
) -> Result<Vec<SearchResult>> {
    let accept_language = if accepts_russian(query) {
        RU_ACCEPT_LANGUAGE
    } else {
        DEFAULT_ACCEPT_LANGUAGE
    };
    let url = format!(
        "https://search.brave.com/search?q={}&source=web",
        percent_encode(query)
    );
    let resp = search_headers(client.get(&url), accept_language)
        .send()
        .await?;
    if !resp.status().is_success() {
        anyhow::bail!("Brave HTTP {}", resp.status());
    }
    let body = read_body_capped(resp, MAX_SEARCH_BODY_BYTES)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    if contains_ascii_ci(&body, "captcha") || contains_ascii_ci(&body, "challenge") {
        anyhow::bail!("Brave returned a bot challenge");
    }
    let mut results = parse_brave_results(&body);
    results.truncate(max_results.max(1));
    Ok(results)
}

/// DuckDuckGo's HTML endpoint (`html.duckduckgo.com/html/`). Links are cloaked
/// behind `//duckduckgo.com/l/?uddg=<percent-encoded-url>`.
pub async fn duckduckgo_html_search(
    client: &Client,
    query: &str,
    max_results: usize,
) -> Result<Vec<SearchResult>> {
    let cyrillic = accepts_russian(query);
    let accept_language = if cyrillic {
        RU_ACCEPT_LANGUAGE
    } else {
        DEFAULT_ACCEPT_LANGUAGE
    };
    let url = if cyrillic {
        format!(
            "https://html.duckduckgo.com/html/?q={}&kl=ru-ru",
            percent_encode(query)
        )
    } else {
        format!(
            "https://html.duckduckgo.com/html/?q={}",
            percent_encode(query)
        )
    };
    let resp = search_headers(client.get(&url), accept_language)
        .send()
        .await?;
    if !resp.status().is_success() {
        anyhow::bail!("DuckDuckGo HTTP {}", resp.status());
    }
    let body = read_body_capped(resp, MAX_SEARCH_BODY_BYTES)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    let mut results = parse_duckduckgo_results(&body);
    if results.is_empty()
        && (contains_ascii_ci(&body, "captcha")
            || contains_ascii_ci(&body, "challenge")
            || contains_ascii_ci(&body, "anomaly"))
    {
        anyhow::bail!("DuckDuckGo returned a bot challenge");
    }
    results.truncate(max_results.max(1));
    Ok(results)
}

/// Bing's RSS search feed (`format=rss`) — not captcha-gated like its HTML
/// page and returns stable direct links with descriptions.
pub async fn bing_rss_search(
    client: &Client,
    query: &str,
    max_results: usize,
) -> Result<Vec<SearchResult>> {
    let count = max_results.clamp(1, 10);
    let accept_language = if accepts_russian(query) {
        RU_ACCEPT_LANGUAGE
    } else {
        DEFAULT_ACCEPT_LANGUAGE
    };
    let url = format!(
        "https://www.bing.com/search?q={}&format=rss&count={}",
        percent_encode(query),
        count
    );
    let resp = search_headers(client.get(&url), accept_language)
        .send()
        .await?;
    if !resp.status().is_success() {
        anyhow::bail!("Bing HTTP {}", resp.status());
    }
    let body = read_body_capped(resp, MAX_SEARCH_BODY_BYTES)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    let mut results = parse_bing_rss(&body);
    results.truncate(max_results.max(1));
    Ok(results)
}

// --- Parsers -----------------------------------------------------------------

/// Parses Bing's RSS search feed. Each `<item>` carries a direct link, title
/// and HTML description; malformed or empty items are skipped.
pub fn parse_bing_rss(xml: &str) -> Vec<SearchResult> {
    static ITEM: OnceLock<Regex> = OnceLock::new();
    let item_re = ITEM.get_or_init(|| Regex::new(r"(?s)<item>(.*?)</item>").unwrap());
    let mut results = Vec::new();
    let mut seen = HashSet::new();
    for block in item_re.captures_iter(xml) {
        let block = block.get(1).map(|m| m.as_str()).unwrap_or("");
        let title = xml_tag(block, "title");
        let url = xml_tag(block, "link");
        if title.is_empty() || !(url.starts_with("https://") || url.starts_with("http://")) {
            continue;
        }
        if let Some(host) = host_of_url(&url) {
            if host == "bing.com" || host == "www.bing.com" {
                continue;
            }
        }
        let description = xml_tag(block, "description");
        let snippet = clean_inline(&strip_html(&description));
        if seen.insert(url.clone()) {
            results.push(SearchResult {
                title: clip(&title, 200),
                url,
                snippet: clip(&snippet, 320),
                score: 0.4,
            });
        }
    }
    results
}

fn xml_tag(block: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let Some(start) = block.find(&open) else {
        return String::new();
    };
    let rest = &block[start + open.len()..];
    let Some(end) = rest.find(&close) else {
        return String::new();
    };
    decode_entities(&clean_inline(&rest[..end]))
}

/// Parses DuckDuckGo's HTML endpoint.
pub fn parse_duckduckgo_results(html: &str) -> Vec<SearchResult> {
    static LINK: OnceLock<Regex> = OnceLock::new();
    static SNIPPET: OnceLock<Regex> = OnceLock::new();
    let link_re = LINK.get_or_init(|| {
        Regex::new(r#"(?s)<a[^>]*class="result__a"[^>]*href="([^"]+)"[^>]*>(.*?)</a>"#).unwrap()
    });
    let snippet_re = SNIPPET
        .get_or_init(|| Regex::new(r#"(?s)class="result__snippet"[^>]*>(.*?)</a>"#).unwrap());
    let marker = "<div class=\"result results_links";
    let mut starts: Vec<usize> = Vec::new();
    let mut cursor = 0;
    while let Some(offset) = html[cursor..].find(marker) {
        starts.push(cursor + offset);
        cursor += offset + marker.len();
    }
    let mut results = Vec::new();
    let mut seen = HashSet::new();
    for (index, start) in starts.iter().enumerate() {
        let end = starts.get(index + 1).copied().unwrap_or(html.len());
        let block = &html[*start..end];
        let Some(link) = link_re.captures(block) else {
            continue;
        };
        let href = decode_entities(link.get(1).map(|m| m.as_str()).unwrap_or(""));
        let Some(url) = duckduckgo_url(&href) else {
            continue;
        };
        let title = clean_inline(link.get(2).map(|m| m.as_str()).unwrap_or(""));
        if title.is_empty() {
            continue;
        }
        let snippet = snippet_re
            .captures(block)
            .map(|c| clean_inline(c.get(1).map(|m| m.as_str()).unwrap_or("")))
            .unwrap_or_default();
        if seen.insert(url.clone()) {
            results.push(SearchResult {
                title: clip(&title, 200),
                url,
                snippet: clip(&snippet, 320),
                score: 0.5,
            });
        }
    }
    results
}

fn duckduckgo_url(href: &str) -> Option<String> {
    if href.starts_with("http://") || href.starts_with("https://") {
        return Some(href.to_string());
    }
    if let Some(rest) = href.split_once("uddg=").map(|(_, rest)| rest) {
        let encoded = rest.split('&').next().unwrap_or(rest);
        let decoded = percent_decode(encoded);
        if decoded.starts_with("http://") || decoded.starts_with("https://") {
            return Some(decoded);
        }
    }
    if let Some(stripped) = href.strip_prefix("//") {
        return Some(format!("https://{stripped}"));
    }
    None
}

/// Parses Brave's HTML search result page into organic web results only.
pub fn parse_brave_results(html: &str) -> Vec<SearchResult> {
    static CITE: OnceLock<Regex> = OnceLock::new();
    static TITLE: OnceLock<Regex> = OnceLock::new();
    static SNIPPET: OnceLock<Regex> = OnceLock::new();
    static DESCRIPTION: OnceLock<Regex> = OnceLock::new();
    let cite_re = CITE
        .get_or_init(|| Regex::new(r#"(?s)<cite[^>]*snippet-url[^>]*>([\s\S]*?)</cite>"#).unwrap());
    let title_re = TITLE.get_or_init(|| {
        Regex::new(r#"(?s)<div[^>]*class="title search-snippet-title[^"]*"[^>]*>([\s\S]*?)</div>"#)
            .unwrap()
    });
    let snippet_re = SNIPPET.get_or_init(|| {
        Regex::new(r#"(?s)<div class="content[^"]*"[^>]*>([\s\S]*?)</div>"#).unwrap()
    });
    let description_re = DESCRIPTION.get_or_init(|| {
        Regex::new(r#"(?s)<div class="description[^"]*"[^>]*>([\s\S]*?)</div>"#).unwrap()
    });

    let marker = "<div class=\"snippet ";
    let mut starts: Vec<usize> = Vec::new();
    let mut cursor = 0;
    while let Some(offset) = html[cursor..].find(marker) {
        starts.push(cursor + offset);
        cursor += offset + marker.len();
    }
    let mut results: Vec<SearchResult> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (index, start) in starts.iter().enumerate() {
        let end = starts.get(index + 1).copied().unwrap_or(html.len());
        let block = &html[*start..end];
        let Some(open_end) = block.find('>') else {
            continue;
        };
        let opening = &block[..open_end];
        if !opening.contains("data-type=\"web\"") {
            continue;
        }
        let Some(cite_cap) = cite_re.captures(block) else {
            continue;
        };
        // Svelte hydration comments split URLs mid-token, so cite markup must
        // be stripped without inserting spaces.
        let cite_text = strip_markup_tight(cite_cap.get(1).map(|m| m.as_str()).unwrap_or(""));
        let Some(url) = cite_to_url(&cite_text) else {
            continue;
        };
        let Some(title_cap) = title_re.captures(block) else {
            continue;
        };
        let title = clean_inline(title_cap.get(1).map(|m| m.as_str()).unwrap_or(""));
        if title.is_empty() {
            continue;
        }
        let snippet = snippet_re
            .captures(block)
            .or_else(|| description_re.captures(block))
            .map(|cap| clean_inline(cap.get(1).map(|m| m.as_str()).unwrap_or("")))
            .unwrap_or_default();
        if !seen.insert(url.clone()) {
            continue;
        }
        results.push(SearchResult {
            title,
            url,
            snippet: clip(&snippet, 320),
            score: 0.6,
        });
    }
    results
}

fn cite_to_url(cite_text: &str) -> Option<String> {
    let mut parts = cite_text
        .split(|c: char| c == '›' || c.is_whitespace())
        .map(str::trim)
        .filter(|part| !part.is_empty());
    let origin = parts.next()?;
    if !(origin.starts_with("https://") || origin.starts_with("http://")) {
        return None;
    }
    let rest: Vec<&str> = parts.collect();
    if rest.is_empty() {
        return Some(origin.to_string());
    }
    Some(format!(
        "{}/{}",
        origin.trim_end_matches('/'),
        rest.join("/").trim_start_matches('/')
    ))
}

// --- URL helpers -------------------------------------------------------------

/// Extracts a lowercase host from an absolute http(s) URL, without port or
/// trailing dot. Returns `None` for unparseable or credential-bearing URLs.
pub(crate) fn host_of_url(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let host = if let Some(after_bracket) = authority.strip_prefix('[') {
        let end = after_bracket.find(']')?;
        &after_bracket[..end]
    } else {
        authority.split(':').next().unwrap_or(authority)
    };
    let host = host.trim_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        None
    } else {
        Some(host)
    }
}

/// Russian domains (host `.ru` or `ru.*` locale subdomain) are untrusted and
/// filtered out of web search results.
pub(crate) fn is_ru_domain_url(url: &str) -> bool {
    let Some(host) = host_of_url(url) else {
        return false;
    };
    host.ends_with(".ru") || host == "ru" || host.starts_with("ru.")
}

/// Validates a URL the page opener is allowed to fetch: http(s) only, no
/// credentials, no local/single-label hosts and no non-public IP literals.
/// Hostnames are not DNS-resolved here — the opener is best-effort and the
/// network boundary is enforced by rejecting literal private addresses.
pub(crate) fn validate_open_url(raw: &str) -> Result<(), String> {
    let url = raw.trim();
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| "only http(s) URLs can be opened".to_string())?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(format!("unsupported URL scheme: {scheme}"));
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return Err("URL has no host".to_string());
    }
    if authority.contains('@') {
        return Err("URLs with embedded credentials are not allowed".to_string());
    }
    let (host, bracketed) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let end = after_bracket
            .find(']')
            .ok_or_else(|| "malformed IPv6 host".to_string())?;
        (after_bracket[..end].to_string(), true)
    } else {
        (
            authority
                .split(':')
                .next()
                .unwrap_or(authority)
                .trim_matches('.')
                .to_ascii_lowercase(),
            false,
        )
    };
    if host.is_empty() {
        return Err("URL has no host".to_string());
    }
    if bracketed {
        let ip: IpAddr = host
            .parse()
            .map_err(|_| format!("malformed IPv6 host: {host}"))?;
        if !is_public_ip(ip) {
            return Err(format!("refusing to open non-public address: {ip}"));
        }
        return Ok(());
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        if !is_public_ip(ip) {
            return Err(format!("refusing to open non-public address: {ip}"));
        }
        return Ok(());
    }
    if host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".home.arpa")
    {
        return Err(format!("refusing to open local host: {host}"));
    }
    if !host.contains('.') {
        return Err(format!("refusing to open single-label host: {host}"));
    }
    Ok(())
}

pub(crate) fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = ipv4_mapped(v6) {
                return is_public_v4(mapped);
            }
            let segments = v6.segments();
            let unique_local = (segments[0] & 0xfe00) == 0xfc00;
            let link_local = (segments[0] & 0xffc0) == 0xfe80;
            let site_local = (segments[0] & 0xffc0) == 0xfec0;
            let multicast = (segments[0] & 0xff00) == 0xff00;
            let doc = segments[0] == 0x2001 && segments[1] == 0x0db8;
            !(v6.is_loopback()
                || v6.is_unspecified()
                || unique_local
                || link_local
                || site_local
                || multicast
                || doc)
        }
    }
}

fn ipv4_mapped(v6: Ipv6Addr) -> Option<Ipv4Addr> {
    let s = v6.segments();
    if s[0..5] == [0, 0, 0, 0, 0] && s[5] == 0xffff {
        let o = v6.octets();
        return Some(Ipv4Addr::new(o[12], o[13], o[14], o[15]));
    }
    None
}

fn is_public_v4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    if v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_multicast()
        || v4.is_documentation()
        || o[0] == 0
        || o[0] >= 240
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // CGNAT 100.64/10
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // IETF protocol assignments
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19)) // benchmarking
        || (o[0] == 192 && o[1] == 0 && o[2] == 2) // TEST-NET-1
        || (o[0] == 198 && o[1] == 51 && o[2] == 100) // TEST-NET-2
        || (o[0] == 203 && o[1] == 0 && o[2] == 113)
    // TEST-NET-3
    {
        return false;
    }
    true
}

// --- Text and HTML helpers ---------------------------------------------------

fn title_tag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)<title[^>]*>([\s\S]*?)</title>").unwrap())
}

fn html_chrome_res() -> &'static [Regex] {
    static RES: OnceLock<Vec<Regex>> = OnceLock::new();
    RES.get_or_init(|| {
        [
            r"(?i)<script[\s\S]*?</script>",
            r"(?i)<style[\s\S]*?</style>",
            r"(?i)<noscript[\s\S]*?</noscript>",
            r"(?i)<svg[\s\S]*?</svg>",
            r"(?i)<template[\s\S]*?</template>",
            r"(?i)<iframe[\s\S]*?</iframe>",
            r"(?i)<nav[\s\S]*?</nav>",
            r"(?i)<footer[\s\S]*?</footer>",
            r"(?i)<header[\s\S]*?</header>",
            r"(?i)<!--[\s\S]*?-->",
        ]
        .iter()
        .filter_map(|pattern| Regex::new(pattern).ok())
        .collect()
    })
}

fn block_break_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)<(?:br\s*/?|/p|/div|/li|/h[1-6]|/tr|/td|/th|/section|/article|/blockquote|/pre|/table|/ul|/ol|/dd|/dt)>",
        )
        .unwrap()
    })
}

fn comment_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<!--[\s\S]*?-->").unwrap())
}

fn tag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<[^>]*>").unwrap())
}

fn meta_tag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)<meta\s+[^>]*>").unwrap())
}

fn meta_attr_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?i)([a-z:-]+)\s*=\s*(?:"([^"]*)"|'([^']*)')"#).unwrap())
}

fn meta_tag_attrs(tag: &str) -> HashMap<String, String> {
    let mut attrs = HashMap::new();
    for cap in meta_attr_re().captures_iter(tag) {
        let key = cap.get(1).map(|m| m.as_str().to_ascii_lowercase());
        let value = cap
            .get(2)
            .or_else(|| cap.get(3))
            .map(|m| m.as_str().to_string());
        if let (Some(key), Some(value)) = (key, value) {
            attrs.insert(key, value);
        }
    }
    attrs
}

fn meta_content(html: &str, names: &[&str]) -> String {
    for cap in meta_tag_re().captures_iter(html) {
        let Some(tag) = cap.get(0) else { continue };
        let attrs = meta_tag_attrs(tag.as_str());
        let key = attrs
            .get("name")
            .or_else(|| attrs.get("property"))
            .map(|value| value.to_ascii_lowercase());
        if let Some(key) = key {
            if names.iter().any(|name| *name == key) {
                if let Some(content) = attrs.get("content") {
                    let cleaned = clean_inline(content);
                    if !cleaned.is_empty() {
                        return cleaned;
                    }
                }
            }
        }
    }
    String::new()
}

/// Converts an HTML document into readable text: strips scripts/styles/nav
/// chrome, turns block boundaries into newlines, decodes entities and collapses
/// whitespace. Returns `(title, text)`.
pub(crate) fn html_to_text(html: &str) -> (String, String) {
    let mut title = title_tag_re()
        .captures(html)
        .map(|cap| clean_inline(cap.get(1).map(|m| m.as_str()).unwrap_or("")))
        .unwrap_or_default();
    if title.is_empty() {
        title = meta_content(html, &["og:title", "twitter:title"]);
    }
    let mut cleaned: Cow<'_, str> = Cow::Borrowed(html);
    for re in html_chrome_res() {
        if let Cow::Owned(next) = re.replace_all(&cleaned, " ") {
            cleaned = Cow::Owned(next);
        }
    }
    if let Cow::Owned(next) = block_break_re().replace_all(&cleaned, "\n") {
        cleaned = Cow::Owned(next);
    }
    let text = strip_html(&cleaned);
    let mut text = normalize_whitespace(&text);
    if text.chars().count() < 100 {
        let description = meta_content(
            html,
            &["description", "og:description", "twitter:description"],
        );
        if !description.is_empty() && !text.contains(&description) {
            if text.is_empty() {
                text = description;
            } else {
                text.push('\n');
                text.push_str(&description);
            }
        }
    }
    (title, text)
}

/// Removes comments and tags and decodes entities (no whitespace collapsing).
pub(crate) fn strip_markup_tight(input: &str) -> String {
    let mut cleaned: Cow<'_, str> = Cow::Borrowed(input);
    if let Cow::Owned(next) = comment_re().replace_all(&cleaned, "") {
        cleaned = Cow::Owned(next);
    }
    if let Cow::Owned(next) = tag_re().replace_all(&cleaned, "") {
        cleaned = Cow::Owned(next);
    }
    decode_entities(&cleaned)
}

pub(crate) fn strip_html(input: &str) -> String {
    let mut cleaned: Cow<'_, str> = Cow::Borrowed(input);
    if let Cow::Owned(next) = comment_re().replace_all(&cleaned, " ") {
        cleaned = Cow::Owned(next);
    }
    if let Cow::Owned(next) = tag_re().replace_all(&cleaned, " ") {
        cleaned = Cow::Owned(next);
    }
    decode_entities(&cleaned)
}

pub(crate) fn clean_inline(input: &str) -> String {
    let text = strip_html(input);
    collapse_spaces(&text)
}

fn collapse_spaces(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (index, word) in text.split_whitespace().enumerate() {
        if index > 0 {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

pub(crate) fn normalize_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let push_line = |raw_line: &str, out: &mut String| {
        let mut empty = true;
        for word in raw_line.split_whitespace() {
            if !empty {
                out.push(' ');
            }
            out.push_str(word);
            empty = false;
        }
        if !empty {
            out.push('\n');
        }
    };
    let bytes = input.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\n' || bytes[i] == b'\r' {
            push_line(&input[start..i], &mut out);
            if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
                i += 2;
            } else {
                i += 1;
            }
            start = i;
        } else {
            i += 1;
        }
    }
    push_line(&input[start..], &mut out);
    while out.ends_with('\n') {
        out.pop();
    }
    out
}

pub(crate) fn decode_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        let semi = after
            .char_indices()
            .take(13)
            .find(|(_, c)| *c == ';')
            .map(|(idx, _)| idx);
        let Some(semi) = semi else {
            out.push('&');
            rest = &after[1..];
            continue;
        };
        let entity = &after[1..semi];
        let decoded = if let Some(num) = entity.strip_prefix('#') {
            let code = if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
                u32::from_str_radix(hex, 16).ok()
            } else {
                num.parse::<u32>().ok()
            };
            code.and_then(char::from_u32).map(|c| c.to_string())
        } else {
            match entity {
                "amp" => Some("&".to_string()),
                "lt" => Some("<".to_string()),
                "gt" => Some(">".to_string()),
                "quot" => Some("\"".to_string()),
                "apos" | "#39" => Some("'".to_string()),
                "nbsp" => Some(" ".to_string()),
                "mdash" => Some("—".to_string()),
                "ndash" => Some("–".to_string()),
                "hellip" => Some("…".to_string()),
                "rsquo" => Some("’".to_string()),
                "lsquo" => Some("‘".to_string()),
                "ldquo" => Some("“".to_string()),
                "rdquo" => Some("”".to_string()),
                "laquo" => Some("«".to_string()),
                "raquo" => Some("»".to_string()),
                "copy" => Some("©".to_string()),
                "middot" => Some("·".to_string()),
                _ => None,
            }
        };
        match decoded {
            Some(value) => {
                out.push_str(&value);
                rest = &after[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &after[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

pub(crate) fn clip(text: &str, max_chars: usize) -> String {
    if text.len() <= max_chars || text.chars().count() <= max_chars {
        return text.to_string();
    }
    if max_chars == 0 {
        return String::new();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Picks the paragraphs most relevant to `question`, preserving their original
/// order. Always keeps the opening of the page so context is not lost.
pub(crate) fn select_relevant(text: &str, question: &str, budget: usize) -> String {
    if text.len() <= budget || text.chars().count() <= budget {
        return text.to_string();
    }
    let terms: Vec<String> = question
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.chars().count() >= 3)
        .map(str::to_string)
        .collect();
    let paragraphs: Vec<(&str, usize)> = text
        .split('\n')
        .map(str::trim)
        .filter_map(|paragraph| {
            let chars = paragraph.chars().count();
            (chars >= 8).then_some((paragraph, chars))
        })
        .collect();
    if terms.is_empty() || paragraphs.is_empty() {
        return clip(text, budget);
    }
    let mut scored: Vec<(usize, usize, usize)> = Vec::with_capacity(paragraphs.len());
    for (index, (paragraph, chars)) in paragraphs.iter().enumerate() {
        let score: usize = if paragraph.is_ascii() {
            terms
                .iter()
                .map(|term| count_matches_ascii(paragraph, term))
                .sum()
        } else {
            let lowered = paragraph.to_lowercase();
            terms
                .iter()
                .map(|term| lowered.matches(term.as_str()).count())
                .sum()
        };
        scored.push((score, index, *chars));
    }
    let mut chosen: Vec<usize> = vec![0];
    let mut used = paragraphs[0].1.min(budget) + 2;
    let mut candidates: Vec<(usize, usize)> = scored
        .iter()
        .filter(|(score, index, _)| *index != 0 && *score > 0)
        .map(|(score, index, _)| (*score, *index))
        .collect();
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    for (_, index) in candidates {
        let chars = paragraphs[index].1 + 2;
        if used + chars > budget {
            continue;
        }
        chosen.push(index);
        used += chars;
    }
    chosen.sort_unstable();
    let mut out = String::new();
    for index in chosen {
        let paragraph = paragraphs[index].0;
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(paragraph);
    }
    if out.is_empty() {
        return clip(text, budget);
    }
    clip(&out, budget)
}

pub(crate) fn count_matches_ascii(haystack: &str, needle: &str) -> usize {
    if needle.is_empty() || !needle.is_ascii() || needle.len() > haystack.len() {
        return 0;
    }
    let hay = haystack.as_bytes();
    let ndl = needle.as_bytes();
    let mut count = 0usize;
    let mut i = 0usize;
    while i + ndl.len() <= hay.len() {
        if hay[i..i + ndl.len()].eq_ignore_ascii_case(ndl) {
            count += 1;
            i += ndl.len();
        } else {
            i += 1;
        }
    }
    count
}

pub(crate) fn percent_encode(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            b' ' => out.push('+'),
            _ => {
                out.push('%');
                out.push(HEX[(byte >> 4) as usize] as char);
                out.push(HEX[(byte & 0x0f) as usize] as char);
            }
        }
    }
    out
}

pub(crate) fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| (b as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    let hay = haystack.as_bytes();
    let ndl = needle.as_bytes();
    if ndl.iter().any(|b| !b.is_ascii()) {
        return false;
    }
    let mut i = 0usize;
    while i + ndl.len() <= hay.len() {
        if hay[i..i + ndl.len()].eq_ignore_ascii_case(ndl) {
            return true;
        }
        i += 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_decode_handles_non_ascii_without_panicking() {
        assert_eq!(
            percent_decode("https%3A%2F%2Fexample.org"),
            "https://example.org"
        );
        assert_eq!(percent_decode("bad%🧪tail"), "bad%🧪tail");
        assert_eq!(percent_decode("%"), "%");
        assert_eq!(percent_decode("%zz"), "%zz");
    }

    #[test]
    fn decode_entities_fast_path_and_known_entities() {
        assert_eq!(
            decode_entities("plain text without entities"),
            "plain text without entities"
        );
        assert_eq!(
            decode_entities("a &amp; b &lt; c &#39;d&#39;"),
            "a & b < c 'd'"
        );
        assert_eq!(
            decode_entities("a &amp; b &#x27;c&#39; &lt;d&gt;"),
            "a & b 'c' <d>"
        );
        assert_eq!(
            decode_entities("unknown &bogus; kept"),
            "unknown &bogus; kept"
        );
        assert_eq!(decode_entities("trailing &"), "trailing &");
    }

    #[test]
    fn strip_markup_tight_removes_comments_and_tags() {
        let raw =
            "https://<!--[0-->rust-lang.github.io <!--[-1--><span>› async-book</span><!--]-->";
        assert_eq!(
            strip_markup_tight(raw),
            "https://rust-lang.github.io › async-book"
        );
    }

    #[test]
    fn count_matches_ascii_is_case_insensitive_and_matches_lowercase() {
        assert_eq!(count_matches_ascii("Rust ASYNC async", "async"), 2);
        assert_eq!(count_matches_ascii("Rust ASYNC async", "rust"), 1);
        assert_eq!(count_matches_ascii("abc", "abcd"), 0);
        assert_eq!(count_matches_ascii("abc", ""), 0);
    }

    #[test]
    fn percent_encode_matches_rfc3986_unreserved() {
        assert_eq!(percent_encode("rust+async"), "rust%2Basync");
        assert_eq!(percent_encode("rust async"), "rust+async");
        assert_eq!(percent_encode("a-b_c.d~e"), "a-b_c.d~e");
    }

    #[test]
    fn cite_to_url_rebuilds_brave_cloaked_links() {
        assert_eq!(
            cite_to_url("https://rust-lang.github.io › async-book").as_deref(),
            Some("https://rust-lang.github.io/async-book")
        );
        assert_eq!(
            cite_to_url("https://doc.rust-lang.org › book  › ch17-00-async-await.html").as_deref(),
            Some("https://doc.rust-lang.org/book/ch17-00-async-await.html")
        );
        assert_eq!(
            cite_to_url("https://book.async.rs").as_deref(),
            Some("https://book.async.rs")
        );
        assert_eq!(cite_to_url("not a url"), None);
    }

    #[test]
    fn parse_bing_rss_extracts_items_and_skips_junk() {
        let xml = r#"<?xml version="1.0"?><rss><channel><title>Bing</title>
          <item><title>Rust Programming Language</title><link>https://rust-lang.org/</link>
            <description>Rust is &lt;b&gt;fast&lt;/b&gt; and memory-efficient &amp;amp; safe.</description></item>
          <item><title>No link</title><description>skip me</description></item>
          <item><title>Dup</title><link>https://rust-lang.org/</link><description>dup</description></item>
          <item><title>Docs</title><link>https://doc.rust-lang.org/book/</link>
            <description>Official Rust book</description></item>
        </channel></rss>"#;
        let results = parse_bing_rss(xml);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].title, "Rust Programming Language");
        assert_eq!(results[0].url, "https://rust-lang.org/");
        assert!(results[0]
            .snippet
            .contains("fast and memory-efficient & safe"));
        assert_eq!(results[1].url, "https://doc.rust-lang.org/book/");
        assert_eq!(results[0].score, 0.4);
    }

    #[test]
    fn parse_duckduckgo_results_decodes_cloaked_links() {
        let html = r#"<div class="result results_links results_links_deep web-result">
          <div class="links_main result__body">
            <h2 class="result__title">
              <a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.org%2Fnews%3Fa%3D1&amp;rut=xyz">Example News</a>
            </h2>
            <a class="result__snippet" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.org%2Fnews%3Fa%3D1">Fresh <b>headline</b> text.</a>
          </div>
        </div>
        <div class="result results_links">
          <a class="result__a" href="https://direct.example/x">Direct</a>
        </div>"#;
        let results = parse_duckduckgo_results(html);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].url, "https://example.org/news?a=1");
        assert_eq!(results[0].title, "Example News");
        assert_eq!(results[0].snippet, "Fresh headline text.");
        assert_eq!(results[1].url, "https://direct.example/x");
    }

    #[test]
    fn parse_brave_results_extracts_organic_web_results_only() {
        let html = r#"
          <div class="snippet svelte-jmfu5f" data-pos="3" data-type="cluster"><a href="https://x.invalid/">Video cluster</a></div>
          <div class="snippet svelte-jmfu5f" data-pos="0" data-type="web"><div class="result-body"><a href="/go/v1/token">
            <div class="site-name-content"><cite class="snippet-url desktop-small-regular"><!--[0-->https://<!--]-->rust-lang.github.io <!--[-1--><span class="text-ellipsis">› async-book</span><!--]--></cite></div>
            <div class="title search-snippet-title line-clamp-1" title="Introduction">Introduction - Asynchronous Programming in Rust</div></a>
            <div class="generic-snippet"><div class="content desktop-default-regular"><span><strong>This book is a guide</strong> to async Rust &amp; more.</span></div></div>
          </div></div>
          <div class="snippet svelte-jmfu5f" data-pos="4" data-type="web"><div class="result-body"><a href="https://direct.example/page">
            <div class="site-name-content"><cite class="snippet-url"><!--[0-->https://<!--]-->book.async.rs <!--[-1--><span class="text-ellipsis"></span><!--]--></cite></div>
            <div class="title search-snippet-title">Introduction - Async programming in Rust</div></a>
            <div class="generic-snippet"><div class="content">Please note that Rust provides its own book.</div></div>
          </div></div>
          <div class="snippet svelte-jmfu5f" data-pos="5" data-type="web"><div class="result-body"><a href="/go/v1/dup">
            <cite class="snippet-url"><!--[0-->https://<!--]-->book.async.rs</cite>
            <div class="title search-snippet-title">Duplicate result</div></a>
          </div></div>
        "#;
        let results = parse_brave_results(html);
        assert_eq!(results.len(), 2, "clusters and duplicates are skipped");
        assert_eq!(
            results[0].title,
            "Introduction - Asynchronous Programming in Rust"
        );
        assert_eq!(results[0].url, "https://rust-lang.github.io/async-book");
        assert_eq!(
            results[0].snippet,
            "This book is a guide to async Rust & more."
        );
        assert_eq!(results[1].url, "https://book.async.rs");
        assert_eq!(
            results[1].snippet,
            "Please note that Rust provides its own book."
        );
    }

    #[test]
    fn host_of_url_extracts_normalized_hosts() {
        assert_eq!(
            host_of_url("https://WWW.Reuters.com/news/x?y=1").as_deref(),
            Some("www.reuters.com")
        );
        assert_eq!(
            host_of_url("https://ru.tradingview.com:443/x").as_deref(),
            Some("ru.tradingview.com")
        );
        assert_eq!(
            host_of_url("http://example.com").as_deref(),
            Some("example.com")
        );
        assert_eq!(host_of_url("https://user@example.com/x"), None);
        assert_eq!(host_of_url("ftp://example.com/x"), None);
        assert_eq!(host_of_url("not a url"), None);
    }

    #[test]
    fn is_ru_domain_url_blocks_ru_suffix_and_ru_locale() {
        for blocked in [
            "https://rbc.ru/x",
            "https://ru.tradingview.com/x",
            "https://site.ru/",
        ] {
            assert!(is_ru_domain_url(blocked), "{blocked} should be filtered");
        }
        for allowed in ["https://reuters.com/x", "https://example.com/ru/page"] {
            assert!(!is_ru_domain_url(allowed), "{allowed} should pass");
        }
    }

    #[test]
    fn ssrf_guard_rejects_local_and_private_targets() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "0.0.0.0",
            "100.64.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "fc00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
        ] {
            let parsed: IpAddr = ip.parse().unwrap();
            assert!(!is_public_ip(parsed), "{ip} must be blocked");
        }
        for ip in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "2606:4700:4700::1111",
        ] {
            let parsed: IpAddr = ip.parse().unwrap();
            assert!(is_public_ip(parsed), "{ip} must be allowed");
        }
    }

    #[test]
    fn validate_open_url_rejects_bad_targets() {
        for bad in [
            "file:///etc/passwd",
            "ftp://example.com/x",
            "http://localhost/",
            "http://127.0.0.1:4242/a",
            "http://[::1]/",
            "http://169.254.169.254/latest/meta-data/",
            "http://user:pass@example.com/",
            "http://router/",
            "http://service.internal/",
        ] {
            assert!(validate_open_url(bad).is_err(), "{bad} must be rejected");
        }
        for good in [
            "https://example.com/x",
            "https://93.184.216.34/path",
            "http://sub.example.org:8080/a?b=c",
        ] {
            assert!(validate_open_url(good).is_ok(), "{good} must be allowed");
        }
    }

    #[test]
    fn html_to_text_strips_chrome_and_keeps_paragraphs() {
        let html = r#"<html><head><title>Hello &amp; world</title><style>body{color:red}</style></head>
          <body><nav><a href="/">Home</a></nav><script>var x = 1 < 2;</script>
          <h1>Heading</h1><p>First paragraph &mdash; with entity &#39;quotes&#39;.</p>
          <p>Second paragraph with&nbsp;spaces.</p><footer>Copyright</footer></body></html>"#;
        let (title, text) = html_to_text(html);
        assert_eq!(title, "Hello & world");
        assert!(!text.contains("color:red"));
        assert!(!text.contains("var x"));
        assert!(!text.contains("Home"));
        assert!(!text.contains("Copyright"));
        assert!(text.contains("Heading"));
        assert!(text.contains("First paragraph — with entity 'quotes'."));
        assert!(text.contains("Second paragraph with spaces."));
        assert!(text.contains("\n"), "block elements become line breaks");
    }

    #[test]
    fn html_to_text_uses_meta_description_for_js_shell_pages() {
        let html = r#"<html><head><meta name="description" content="Live crypto prices and market caps"></head><body><div id="root"></div></body></html>"#;
        let (_, text) = html_to_text(html);
        assert_eq!(text, "Live crypto prices and market caps");
    }

    #[test]
    fn html_to_text_falls_back_to_og_title() {
        let html = r#"<html><head><meta property="og:title" content="Fallback Title"></head><body><p>Body text here.</p></body></html>"#;
        let (title, _) = html_to_text(html);
        assert_eq!(title, "Fallback Title");
    }

    #[test]
    fn normalize_whitespace_collapses_spaces_and_blank_runs() {
        assert_eq!(normalize_whitespace("  a   b \n\n\n c\r\n d "), "a b\nc\nd");
    }

    #[test]
    fn select_relevant_keeps_opening_and_best_matches_within_budget() {
        let text = format!(
            "{}\n{}\n{}\n{}",
            "Intro paragraph that is long enough to be kept as the opening context.",
            "Filler paragraph about cooking recipes and gardening tips for the weekend.",
            "The rust async runtime uses a poll loop and wakers to schedule futures.",
            "More filler about travel destinations and hotel reviews in summer."
        );
        let selected = select_relevant(&text, "how does rust async schedule futures", 220);
        assert!(selected.contains("Intro paragraph"));
        assert!(selected.contains("rust async"));
        assert!(!selected.contains("hotel reviews"));
        assert!(selected.chars().count() <= 220);
    }

    #[test]
    fn select_relevant_keeps_a_short_fact_line() {
        let text = format!(
            "{}\n{}\n{}",
            "Welcome to the official Rust programming language website with downloads and docs.",
            "Filler text about community events, conferences and other unrelated topics.",
            "Version 1.100.1"
        );
        let selected = select_relevant(&text, "what is the latest stable version of rust", 200);
        assert!(selected.contains("Version 1.100.1"), "{selected}");
    }

    #[test]
    fn select_relevant_respects_character_budget_for_cyrillic() {
        let text = format!(
            "{}\n{}\n{}\n{}",
            "Вступление — достаточно длинный первый абзац для контекста страницы.",
            "Совершенно посторонний текст про кулинарию и рецепты на выходные.",
            "Курс биткоина резко упал после решения ФРС по ставке.",
            "Ещё немного текста про путешествия и отели летом."
        );
        let selected = select_relevant(&text, "почему упал курс биткоина после фрс", 160);
        assert!(selected.chars().count() <= 160);
        assert!(selected.contains("биткоина"));
    }

    #[test]
    fn clip_never_exceeds_the_budget() {
        assert_eq!(clip("abcdef", 4), "abc…");
        assert_eq!(clip("abc", 10), "abc");
        assert_eq!(clip("abcdef", 0), "");
        assert!(clip(&"я".repeat(50), 10).chars().count() <= 10);
    }
}
