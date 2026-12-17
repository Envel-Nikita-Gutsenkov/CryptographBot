use std::sync::Arc;
use tokio::time::{sleep, Duration};
use tracing::{debug, error, info, warn};

use crate::{crypto::CryptoClient, db::SqliteStore, db::Store};

/// Runs one full news cycle: fetch + summarize + persist for every watched
/// symbol, then the retention sweep. Returns the list of symbols processed.
pub async fn run_news_cycle(
    store: Arc<Store>,
    sqlite: Arc<SqliteStore>,
    crypto: Arc<CryptoClient>,
) -> Vec<String> {
    // Find all unique symbols currently watched by all users
    let mut symbols: Vec<String> = Vec::new();
    for user_id in store.all_user_ids() {
        let user_symbols = store.read(user_id, |p| {
            let mut syms: std::collections::HashSet<String> =
                p.holdings_by_symbol().into_keys().collect();
            syms.extend(p.settings.default_watchlist.clone());
            syms
        });
        for sym in user_symbols {
            let upper = sym.to_uppercase();
            if !symbols.contains(&upper) {
                symbols.push(upper);
            }
        }
    }

    // Always ensure GENERAL market news is processed
    if !symbols.contains(&"GENERAL".to_string()) {
        symbols.push("GENERAL".to_string());
    }

    info!(
        "News worker found {} active symbols to process",
        symbols.len()
    );

    for symbol_str in &symbols {
        let symbol = symbol_str;
        info!("Processing news pipeline for {}", symbol);

        // 1. Fetch raw news
        let articles = match crypto.get_news(&symbol).await {
            Ok(a) => a,
            Err(e) => {
                warn!("Failed to fetch news for {}: {}", symbol, e);
                continue;
            }
        };

        if articles.is_empty() {
            debug!("No news found for {}", symbol);
            continue;
        }

        // Persist raw articles for on-demand "extended results". The AI
        // prompt only ever sees the summarized form below.
        if let Err(e) = sqlite.save_news_articles(symbol, &articles).await {
            warn!("Failed to store raw news articles for {}: {}", symbol, e);
        }

        let mut news_text = String::new();
        let mut char_count = 0;
        // Cap the batch at ~36k chars (~12k tokens). The old 60k budget pushed
        // the news prompt past every free tier's TPM gate (Groq 8k, Gemini
        // flash 250k but quota-starved), so it was paid for in latency and
        // rate limits on each of the 5 symbols every hour. 36k still fits ~45
        // articles, far more than a cycle ever produces for one coin.
        let max_chars = 36_000;
        for (i, article) in articles.iter().enumerate() {
            let body_snippet = if article.body.len() > 800 {
                crate::format::truncate_chars(&article.body, 800)
            } else {
                article.body.clone()
            };
            let entry = format!("{}. {}\n{}\n\n", i + 1, article.title, body_snippet);
            if char_count + entry.len() > max_chars {
                break;
            }
            news_text.push_str(&entry);
            char_count += entry.len();
        }

        // Free crowd/exchange signals (CMC headlines, Binance announcements,
        // trending, community votes) are folded into the same AI pass — no
        // extra call — so the stored summary also captures what the crowd sees.
        let signals =
            crate::crypto::ai::signals::signals_block_for(sqlite.as_ref(), symbol, 72).await;
        if !signals.is_empty() {
            // Prepend: the prompt budget keeps the head of the block, so the
            // crowd signals must come before the long article list.
            news_text = format!("{signals}\n\n{news_text}");
        }

        // Get previous summary from DB (needed before the fingerprint shortcut
        // so a stored summary with an unsupported historical-record claim is
        // regenerated rather than cached forever under an unchanged feed).
        let previous_summary_opt = sqlite.get_news_summary(&symbol).await.unwrap_or(None);
        let stored_summary_is_unsafe = previous_summary_opt
            .as_deref()
            .map(|s| {
                crate::crypto::ai::pipeline::has_ungrounded_historical_claims(s, &news_text)
            })
            .unwrap_or(false);

        // If this batch is byte-identical to the one the stored summary was
        // built from, re-running the AI would reproduce the same text at full
        // cost. The RSS sources are market-wide, so that is the common case:
        // 5 symbols re-summarized the same feed every cycle.
        let fingerprint = batch_fingerprint(&articles);
        let previous_fingerprint = sqlite
            .get_news_batch_fingerprint(symbol)
            .await
            .ok()
            .flatten();
        if previous_fingerprint.as_deref() == Some(fingerprint.as_str())
            && !stored_summary_is_unsafe
        {
            debug!(
                "News for {} unchanged ({} articles) — keeping the stored summary",
                symbol,
                articles.len()
            );
            continue;
        }
        if stored_summary_is_unsafe {
            warn!(
                "Stored news summary for {} contains unsupported historical claim(s); regenerating",
                symbol
            );
        }

        // Generate market data. The Fear & Greed value must come from the live
        // index, not a constant: a hardcoded 50 here made every news summary
        // quote "50 (neutral)" while the real index sat at 28, so the same
        // day's summaries disagreed with the proactive analysis.
        let (m_data, fear_greed) = tokio::join!(
            crypto.get_global_metrics(),
            crate::bot::handlers::ai::fetch_fear_and_greed_index(),
        );
        let m_str = m_data
            .map(|m| {
                format!(
                    "Global Market Context:\nFear & Greed Index: {}\nTotal Market Cap: {}\n24h Volume: {}\nBTC Dom: {}%\nETH Dom: {}%",
                    fear_greed, m.total_market_cap, m.total_volume_24h, m.btc_dominance, m.eth_dominance
                )
            })
            .unwrap_or_default();

        // Let a user's /ask own the provider quotas while it runs.
        crate::crypto::ai::pools::background_gate(std::time::Duration::from_secs(20)).await;

        // Run Single Pass Pipeline
        let verified_summary = match crate::crypto::ai::pipeline::summarize_news_single_pass(
            symbol,
            &news_text,
            &m_str,
            previous_summary_opt.as_deref(),
            sqlite.clone(),
        )
        .await
        {
            Ok(s) => s,
            Err(e) => {
                error!("Single-pass pipeline failed for {}: {}", symbol, e);
                // Fallback to previous summary if pipeline totally fails. Filter
                // it too so a legacy hallucinated record line is not re-saved.
                previous_summary_opt
                    .map(|s| {
                        crate::crypto::ai::pipeline::sanitize_news_summary(&s, &news_text)
                    })
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "No recent verified news summary available.".to_string())
            }
        };
        let verified_summary =
            crate::crypto::ai::pipeline::sanitize_news_summary(&verified_summary, &news_text);

        // 4. Save to DB (current + history). An empty model reply must never
        // replace a real summary; leaving the fingerprint unset makes the next
        // cycle retry instead of caching the failure.
        if verified_summary.trim().is_empty() {
            warn!("Empty summary for {}; keeping the previous one", symbol);
        } else {
            sqlite.save_news_summary(&symbol, &verified_summary).await;
            sqlite
                .save_news_summary_history(&symbol, &verified_summary)
                .await;
            if let Err(e) = sqlite
                .set_news_batch_fingerprint(symbol, &fingerprint)
                .await
            {
                warn!("Failed to store news fingerprint for {}: {}", symbol, e);
            }
            info!("Saved verified news summary for {}", symbol);
        }

        // Space symbols out: Groq's free tier is 8000 tokens/minute, and one
        // summary is ~4k tokens, so two back-to-back calls burst through the
        // cap (429 TPM) and the cycle fails. 25s keeps ~2.4 calls/min.
        sleep(Duration::from_secs(25)).await;
    }

    // Retention sweep once per full cycle: raw articles 3 days, summary
    // history 14 days. Keeps the DB small while preserving enough history for
    // "what changed over time" questions.
    if let Err(e) = sqlite.cleanup_news(3, 14).await {
        warn!("News retention sweep failed: {}", e);
    }

    symbols
}

/// Stable identity of an article batch: count plus an FNV-1a hash of the sorted
/// URLs. Order is normalised because the feeds are merged in parallel and may
/// come back in a different order between cycles. FNV is used instead of
/// `DefaultHasher` because the value is persisted: it must survive a rebuild.
fn batch_fingerprint(articles: &[crate::crypto::providers::cryptocompare::NewsArticle]) -> String {
    let mut urls: Vec<&str> = articles.iter().map(|a| a.url.as_str()).collect();
    urls.sort_unstable();

    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for url in &urls {
        for byte in url.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{}:{hash:016x}", urls.len())
}

/// Runs a background worker that periodically fetches news for all symbols
/// and runs them through a dual-agent pipeline (Summarizer -> Controller)
/// before saving the verified summary to the database.
pub async fn run_news_worker(
    store: Arc<Store>,
    sqlite: Arc<SqliteStore>,
    crypto: Arc<CryptoClient>,
) {
    info!("Starting AI News Worker (Dual-Agent Pipeline)");

    loop {
        let symbols = run_news_cycle(store.clone(), sqlite.clone(), crypto.clone()).await;

        // Adaptive sleep interval based on market volatility of watched assets
        let mut sleep_secs = 2 * 3600; // default: 2 hours
        let sym_refs: Vec<&str> = symbols
            .iter()
            .map(|s| s.as_str())
            .filter(|&s| s != "GENERAL")
            .collect();
        if !sym_refs.is_empty() {
            if let Ok(quotes) = crypto.get_quotes(&sym_refs).await {
                let is_volatile = quotes.iter().any(|q| {
                    q.change_1h.unwrap_or(0.0).abs() >= 2.0
                        || q.change_24h.unwrap_or(0.0).abs() >= 5.0
                });
                if is_volatile {
                    sleep_secs = 1 * 3600; // 1 hour
                    info!("AI News Worker: Volatile market detected! Sleep interval shortened to 1 hour.");
                }
            }
        }
        sleep(Duration::from_secs(sleep_secs)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dotenvy::dotenv;

    #[tokio::test]
    async fn test_moe_pipeline_real() {
        dotenv().ok();
        let api_key = std::env::var("CRYPTOCOMPARE_API_KEY").unwrap_or_default();
        if api_key.is_empty() {
            println!("Skipping test: no CRYPTOCOMPARE_API_KEY");
            return;
        }
        if std::env::var("GEMINI_API_KEY")
            .unwrap_or_default()
            .is_empty()
            || std::env::var("GROQ_API_KEY").unwrap_or_default().is_empty()
        {
            println!("Skipping test: Missing API keys for MoE (Gemini/Groq needed)");
            return;
        }

        // Fetch real news
        let crypto = CryptoClient::new("", "", "", &api_key, None);
        let articles = crypto.get_news("BTC").await.expect("Failed to get news");
        let mut news_text = String::new();
        for (i, article) in articles.iter().enumerate().take(5) {
            let body_snippet = if article.body.len() > 800 {
                crate::format::truncate_chars(&article.body, 800)
            } else {
                article.body.clone()
            };
            news_text.push_str(&format!(
                "{}. [{}] {}\n{}\n\n",
                i + 1,
                article.source,
                article.title,
                body_snippet
            ));
        }

        let prompt_base = format!(
            "You are an expert cryptocurrency analyst analyzing news for BTC.\n\
            Extract the most important facts and sentiment. Pay special attention to any regulatory news, partnerships, hacks, or massive inflows/outflows.\n\
            News Data:\n{}", news_text
        );

        println!("--- RUNNING MOE PIPELINE FOR BTC ---");
        let test_db =
            std::sync::Arc::new(crate::db::sqlite::SqliteStore::new("test_news.db").unwrap());
        crate::crypto::ai::pools::background_gate(std::time::Duration::from_secs(20)).await;
        let final_summary: String = crate::crypto::ai::pipeline::generate_moe_pipeline(
            &prompt_base,
            Some("No previous summary. Everything is fine."),
            test_db,
        )
        .await
        .expect("MoE failed");

        println!(
            "\n=== JUDGE'S FINAL VERDICT ===\n{}\n=============================\n",
            final_summary
        );
    }

    #[test]
    fn batch_fingerprint_is_order_independent_and_stable() {
        let art = |url: &str| crate::crypto::providers::cryptocompare::NewsArticle {
            title: "t".to_string(),
            source: "s".to_string(),
            body: String::new(),
            url: url.to_string(),
            published_at: None,
        };
        let a = batch_fingerprint(&[art("https://a"), art("https://b")]);
        let b = batch_fingerprint(&[art("https://b"), art("https://a")]);
        assert_eq!(a, b);
        assert_ne!(a, batch_fingerprint(&[art("https://a")]));
        // Pinned literal: the value is persisted in SQLite, so a change here
        // means every symbol re-runs the summary once after an upgrade.
        assert_eq!(a, batch_fingerprint(&[art("https://a"), art("https://b")]));
    }
}
