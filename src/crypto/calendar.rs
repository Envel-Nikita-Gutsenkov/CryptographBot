//! Economic & crypto event calendar — the "key dates" a plan can be built
//! around (FOMC, CPI, Non-Farm Payrolls, monthly options expiry, …).
//!
//! Macro events come from the public ForexFactory weekly feed (no API key).
//! Crypto-native dates (monthly / quarterly options expiry) are computed
//! locally so the calendar still has content when the network feed is down.
//! Results are cached in-process for a few hours — the feed is free and rate
//! limited, and the calendar changes at most once a week.
//!
//! Everything degrades gracefully: a failed fetch yields the locally computed
//! crypto dates, never an error the caller has to handle.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use chrono::{DateTime, Datelike, Duration as ChronoDuration, NaiveDate, Utc, Weekday};
use serde::Deserialize;

/// How long a fetched macro calendar stays cached.
const CACHE_TTL: Duration = Duration::from_secs(6 * 3600);
/// Network timeout for one feed fetch.
const FETCH_TIMEOUT: Duration = Duration::from_secs(8);
/// Max events rendered into an /ask context block.
const CONTEXT_MAX_EVENTS: usize = 8;
/// Cap for the context block injected into the prompt.
const CONTEXT_MAX_CHARS: usize = 1400;

const FEED_THIS_WEEK: &str = "https://nfs.faireconomy.media/ff_calendar_thisweek.json";
const FEED_NEXT_WEEK: &str = "https://nfs.faireconomy.media/ff_calendar_nextweek.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    Macro,
    Crypto,
}

#[derive(Debug, Clone)]
pub struct CalendarEvent {
    pub when: DateTime<Utc>,
    pub title: String,
    pub impact: String,
    pub forecast: String,
    pub previous: String,
    pub kind: EventKind,
}

#[derive(Debug, Deserialize)]
struct FeedEvent {
    #[serde(default)]
    title: String,
    #[serde(default)]
    country: String,
    #[serde(default)]
    date: String,
    #[serde(default)]
    impact: String,
    #[serde(default)]
    forecast: String,
    #[serde(default)]
    previous: String,
}

struct CacheEntry {
    at: Instant,
    events: Vec<CalendarEvent>,
}

static CACHE: OnceLock<tokio::sync::Mutex<Option<CacheEntry>>> = OnceLock::new();

fn cache() -> &'static tokio::sync::Mutex<Option<CacheEntry>> {
    CACHE.get_or_init(|| tokio::sync::Mutex::new(None))
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(FETCH_TIMEOUT)
        .use_rustls_tls()
        .user_agent("CryptographBot/1.0 (+https://t.me)")
        .build()
        .unwrap_or_default()
}

async fn fetch_feed(client: &reqwest::Client, url: &str) -> Vec<FeedEvent> {
    match client.get(url).send().await {
        Ok(resp) if resp.status().is_success() => {
            resp.json::<Vec<FeedEvent>>().await.unwrap_or_default()
        }
        Ok(resp) => {
            tracing::warn!("calendar: {url} returned HTTP {}", resp.status());
            Vec::new()
        }
        Err(e) => {
            tracing::warn!("calendar: fetch {url} failed: {e}");
            Vec::new()
        }
    }
}

/// Parse a feed date. ForexFactory emits RFC-3339 with an explicit offset
/// (e.g. `2026-12-10T08:30:00-05:00`); a naive form is accepted as UTC.
fn parse_when(raw: &str) -> Option<DateTime<Utc>> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt.with_timezone(&Utc));
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M:%S"] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(raw, fmt) {
            return Some(naive.and_utc());
        }
    }
    None
}

/// Keep USD high-impact releases — the ones that move crypto the most.
fn is_relevant_macro(ev: &FeedEvent) -> bool {
    ev.country.eq_ignore_ascii_case("USD") && ev.impact.eq_ignore_ascii_case("high")
}

async fn fetch_macro(client: &reqwest::Client) -> Vec<CalendarEvent> {
    let (this, next) = tokio::join!(
        fetch_feed(client, FEED_THIS_WEEK),
        fetch_feed(client, FEED_NEXT_WEEK)
    );
    let mut out = Vec::new();
    for raw in this.into_iter().chain(next) {
        if !is_relevant_macro(&raw) {
            continue;
        }
        let Some(when) = parse_when(&raw.date) else {
            continue;
        };
        out.push(CalendarEvent {
            when,
            title: raw.title,
            impact: raw.impact,
            forecast: raw.forecast,
            previous: raw.previous,
            kind: EventKind::Macro,
        });
    }
    out
}

fn last_friday_of_month(year: i32, month: u32) -> NaiveDate {
    let (ny, nm) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let first_next = NaiveDate::from_ymd_opt(ny, nm, 1).expect("valid month");
    let mut d = first_next - ChronoDuration::days(1);
    while d.weekday() != Weekday::Fri {
        d -= ChronoDuration::days(1);
    }
    d
}

/// Locally computed crypto dates: monthly (and quarterly, in Mar/Jun/Sep/Dec)
/// Deribit-style options expiry — always the last Friday of the month, 08:00
/// UTC.
fn crypto_events(days: i64, now: DateTime<Utc>) -> Vec<CalendarEvent> {
    let horizon = now + ChronoDuration::days(days.max(1));
    let today = now.date_naive();
    let mut out = Vec::new();
    // Walk the current month and the next two so a horizon that crosses a
    // month boundary still finds the next expiry.
    for add in 0..=2 {
        let base = today + ChronoDuration::days(add * 28);
        let year = base.year();
        let month = base.month();
        let last_fri = last_friday_of_month(year, month);
        let Some(naive) = last_fri.and_hms_opt(8, 0, 0) else {
            continue;
        };
        let when = naive.and_utc();
        if when <= now || when > horizon {
            continue;
        }
        let quarterly = matches!(month, 3 | 6 | 9 | 12);
        let title = if quarterly {
            "Quarterly options expiry (Deribit)".to_string()
        } else {
            "Monthly options expiry (Deribit)".to_string()
        };
        out.push(CalendarEvent {
            when,
            title,
            impact: "High".to_string(),
            forecast: String::new(),
            previous: String::new(),
            kind: EventKind::Crypto,
        });
    }
    out
}

/// All upcoming events within `days`, sorted by time. Uses the cache when fresh.
pub async fn upcoming(days: i64) -> Vec<CalendarEvent> {
    let now = Utc::now();
    let mut events = crypto_events(days, now);

    let cached = {
        let guard = cache().lock().await;
        guard
            .as_ref()
            .filter(|c| c.at.elapsed() < CACHE_TTL)
            .map(|c| c.events.clone())
    };
    let macro_events = match cached {
        Some(events) => events,
        None => {
            let fetched = fetch_macro(&http_client()).await;
            if !fetched.is_empty() {
                let mut guard = cache().lock().await;
                *guard = Some(CacheEntry {
                    at: Instant::now(),
                    events: fetched.clone(),
                });
            }
            fetched
        }
    };

    let horizon = now + ChronoDuration::days(days.max(1));
    events.extend(
        macro_events
            .into_iter()
            .filter(|e| e.when >= now - ChronoDuration::minutes(5) && e.when <= horizon),
    );
    events.sort_by_key(|e| e.when);
    events
}

fn truncate(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        return s.to_string();
    }
    let mut out: String = chars.into_iter().take(max).collect();
    out.push('…');
    out
}

/// Compact block injected into the `/ask` prompt so the assistant plans around
/// known dates. Empty when nothing is upcoming.
pub async fn context_block(days: i64) -> String {
    let events = upcoming(days).await;
    if events.is_empty() {
        return String::new();
    }
    let mut lines = vec![format!(
        "UPCOMING KEY DATES (next {days} days, UTC — plan entries around them, do not front-run a high-impact release):"
    )];
    for e in events.iter().take(CONTEXT_MAX_EVENTS) {
        let tag = match e.kind {
            EventKind::Macro => format!(" [USD {}]", e.impact.to_lowercase()),
            EventKind::Crypto => " [crypto]".to_string(),
        };
        let extra = if !e.forecast.is_empty() {
            format!(" f/c {}", e.forecast)
        } else {
            String::new()
        };
        lines.push(format!(
            "- {} {}{}{}",
            e.when.format("%Y-%m-%d %H:%M"),
            e.title,
            tag,
            extra
        ));
    }
    truncate(&lines.join("\n"), CONTEXT_MAX_CHARS)
}

/// Telegram rendering for `/calendar` (times shown in Minsk, UTC+3).
pub async fn format_telegram(days: i64) -> String {
    let events = upcoming(days).await;
    if events.is_empty() {
        return format!(
            "📅 <b>Ключевые даты</b>\n\nНа ближайшие {days} дн. событий не нашёл \
             (внешний календарь недоступен?). Попробуйте позже."
        );
    }
    let offset = chrono::FixedOffset::east_opt(3 * 3600).expect("valid offset");
    let mut last_day = String::new();
    let mut body = String::new();
    for e in &events {
        let local = e.when.with_timezone(&offset);
        let day = local.format("%d.%m (%a)").to_string();
        if day != last_day {
            body.push_str(&format!("\n<b>{day}</b>\n"));
            last_day = day;
        }
        let time = local.format("%H:%M").to_string();
        let tag = match e.kind {
            EventKind::Macro => "🔴",
            EventKind::Crypto => "🟣",
        };
        let extra = if !e.forecast.is_empty() {
            format!(" · прогноз {}", e.forecast)
        } else {
            String::new()
        };
        body.push_str(&format!("{tag} <b>{time}</b> — {}{extra}\n", e.title));
    }
    format!(
        "📅 <b>Ключевые даты</b> · ближайшие {days} дн.\n\
         🔴 макро (USD high) · 🟣 крипто · время по Минску (UTC+3)\n{body}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_when_accepts_offset_and_naive() {
        let a = parse_when("2026-12-10T08:30:00-05:00").unwrap();
        assert_eq!(a.format("%Y-%m-%d %H:%M").to_string(), "2026-12-10 13:30");
        let b = parse_when("2026-12-10 13:30:00").unwrap();
        assert_eq!(b.format("%H:%M").to_string(), "13:30");
        assert!(parse_when("not a date").is_none());
    }

    #[test]
    fn last_friday_is_a_friday_and_in_month() {
        for (y, m) in [(2026, 1), (2026, 2), (2026, 12)] {
            let d = last_friday_of_month(y, m);
            assert_eq!(d.weekday(), Weekday::Fri);
            assert_eq!(d.month(), m);
        }
        // December 2026: the last Friday is the 25th.
        assert_eq!(
            last_friday_of_month(2026, 12),
            NaiveDate::from_ymd_opt(2026, 12, 25).unwrap()
        );
    }

    #[test]
    fn crypto_events_are_sorted_and_within_horizon() {
        let now = DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let evs = crypto_events(40, now);
        assert!(!evs.is_empty());
        for w in evs.windows(2) {
            assert!(w[0].when <= w[1].when);
        }
        let horizon = now + ChronoDuration::days(40);
        for e in &evs {
            assert!(e.when > now && e.when <= horizon);
            assert_eq!(e.kind, EventKind::Crypto);
        }
    }
}
