//! Background alert engine.
//! Wakes every `Config::alert_interval_secs`, evaluates all rules,
//! enforces per-rule cooldown before firing. The tick only reads the quote
//! cache, so it can run often without touching provider rate limits.

use std::sync::Arc;

use chrono::Utc;
use teloxide::{prelude::*, types::ChatId};
use tokio::time::{interval, Duration};
use tracing::{debug, error, warn};

use crate::{
    alerts::rules,
    config::Config,
    crypto::CryptoClient,
    db::Store,
    format::{fmt_pct_signed, fmt_price},
};

pub async fn run(bot: Bot, store: Arc<Store>, cmc: Arc<CryptoClient>, config: Arc<Config>) {
    let tick = Duration::from_secs(config.alert_interval_secs);
    let mut ticker = interval(tick);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        ticker.tick().await;
        debug!("Alert engine tick");

        let user_ids = store.all_user_ids();
        for user_id in user_ids {
            if let Err(e) = process_user(&bot, &store, &cmc, &config, user_id).await {
                warn!("Alert check for user {user_id}: {e}");
            }
        }
    }
}

async fn process_user(
    bot: &Bot,
    store: &Store,
    cmc: &CryptoClient,
    config: &Config,
    user_id: u64,
) -> anyhow::Result<()> {
    let (symbols, rules_snapshot): (Vec<String>, Vec<crate::models::AlertRule>) =
        store.read(user_id, |p| {
            let symbols: Vec<String> = p
                .alerts
                .iter()
                .filter(|r| r.enabled)
                .map(|r| r.symbol.clone())
                .collect();
            let rules = p.alerts.clone();
            (symbols, rules)
        });

    if symbols.is_empty() || is_quiet_hour(store, user_id) {
        return Ok(());
    }

    let sym_refs: Vec<&str> = symbols.iter().map(|s| s.as_str()).collect();
    let quotes = match cmc.get_quotes(&sym_refs).await {
        Ok(q) => q,
        Err(e) => {
            warn!("CMC error during alert check: {e}");
            return Ok(());
        }
    };

    let mut triggered = Vec::new();

    for rule in &rules_snapshot {
        if !rule.enabled {
            continue;
        }

        let quote = match quotes
            .iter()
            .find(|q| q.symbol.eq_ignore_ascii_case(&rule.symbol))
        {
            Some(q) => q,
            None => continue,
        };

        if !rules::is_basic_condition_met(rule, quote) {
            // Only re-arm once the condition has clearly cleared. A value
            // hovering exactly on the threshold used to reset the dedup state
            // every tick and re-fire the alert on the next dip.
            if rules::is_cleared(rule, quote) {
                store.write(user_id, |p| {
                    if let Some(r) = p.alerts.iter_mut().find(|r| r.id == rule.id) {
                        let mut modified = r.consecutive_triggers != 0;
                        r.consecutive_triggers = 0;
                        if r.last_fired_price.is_some() {
                            r.last_fired_price = None;
                            modified = true;
                        }
                        modified
                    } else {
                        false
                    }
                });
            }
            continue;
        }

        if !rules::evaluate(rule, quote) {
            // Reset the streak so "two consecutive confirming ticks" really means
            // consecutive: a condition that flickers true → false → true must not
            // count as back-to-back.
            store.write(user_id, |p| {
                if let Some(r) = p.alerts.iter_mut().find(|r| r.id == rule.id) {
                    r.consecutive_triggers = 0;
                }
            });
            continue;
        }

        let (triggers, can_fire) = store.write(user_id, |p| {
            if let Some(r) = p.alerts.iter_mut().find(|r| r.id == rule.id) {
                r.consecutive_triggers = r.consecutive_triggers.saturating_add(1);
                // Require two consecutive confirming ticks before firing so a
                // single-tick wick / glitched quote cannot trigger an alert.
                let ok = r.consecutive_triggers >= 2 && rules::cooldown_ok(r);
                (r.consecutive_triggers, ok)
            } else {
                (0, false)
            }
        });

        if !can_fire {
            debug!(
                "Rule #{} consecutive={triggers}, waiting for dedup or cooldown",
                rule.id
            );
            continue;
        }

        triggered.push((rule.clone(), quote.clone()));
    }

    if triggered.is_empty() {
        return Ok(());
    }

    // Combine all triggered alerts into one message
    let mut combined_msg = String::new();
    let mut prompt_context = String::new();

    for (i, (rule, quote)) in triggered.iter().enumerate() {
        let detail_escaped = build_alert_message(rule, quote);

        if i > 0 {
            combined_msg.push_str("\n\n---\n\n");
        }
        combined_msg.push_str(&detail_escaped);

        prompt_context.push_str(&format!("- {}\n", plain_detail(rule, quote)));
    }

    // Request AI advice for ALL alerts combined — enriched with the user's
    // portfolio and standing instructions so the model gives a concrete,
    // actionable recommendation instead of a generic market description.
    let ai = crate::crypto::ai::GeminiClient::new(&config.gemini_api_key);
    if ai.is_configured() {
        let req_client = reqwest::Client::new();
        let (portfolio_context, memory_context) = build_user_context(store, user_id);

        // `portfolio_context` lists the user's holdings and average entry
        // prices, but NOT their current market prices. Feeding the model a raw
        // list of live prices let it invert comparisons (claiming BTC was the
        // only coin below average while ETH/SOL/LINK were also below). Compute
        // the comparison itself in code: a deterministic ABOVE/BELOW/AT table
        // that the model is required to copy verbatim.
        let trigger_syms: std::collections::HashSet<String> = triggered
            .iter()
            .map(|(rule, _)| rule.symbol.to_uppercase())
            .collect();
        let mut price_symbols: Vec<String> = store.read(user_id, |p| {
            p.holdings.iter().map(|h| h.symbol.to_uppercase()).collect()
        });
        for (rule, _) in &triggered {
            price_symbols.push(rule.symbol.to_uppercase());
        }
        price_symbols.sort();
        price_symbols.dedup();

        // Start from the quotes we already fetched (the rules' symbols), then
        // refresh with a fetch that also covers portfolio holdings. If that
        // second call fails we still have the trigger symbols.
        let mut live_prices: std::collections::HashMap<String, f64> =
            std::collections::HashMap::new();
        for q in &quotes {
            live_prices.insert(q.symbol.to_uppercase(), q.price_usd);
        }
        if !price_symbols.is_empty() {
            let price_refs: Vec<&str> = price_symbols.iter().map(|s| s.as_str()).collect();
            if let Ok(live) = cmc.get_quotes(&price_refs).await {
                for q in live {
                    live_prices.insert(q.symbol.to_uppercase(), q.price_usd);
                }
            }
        }
        let rows: Vec<PositionRow> = store.read(user_id, |p| {
            let holdings = p.holdings_by_symbol();
            price_symbols
                .iter()
                .map(|sym| PositionRow {
                    symbol: sym.clone(),
                    amount: holdings.get(sym).copied(),
                    avg_entry: p.avg_buy_price(sym),
                    live_price: live_prices.get(sym).copied(),
                    triggered: trigger_syms.contains(sym),
                })
                .collect()
        });
        let price_context = if rows.is_empty() {
            "(no live prices available)".to_string()
        } else {
            format_position_table(&rows)
        };

        let prompt = format!(
            "Current UTC date: {}\nDo not describe past events as upcoming.\n\n\
             The following crypto price alerts just triggered for the user:\n\n{}\n\n\
             The user's current portfolio:\n{}\n\n\
             Position vs live price table — deterministic ground truth computed by code from the user's average entry and live quotes (use ONLY these numbers; never invent or recall prices from memory):\n{}\n\n\
             The user's standing instructions and active goals:\n{}\n\n\
             Give VERY short, ACTIONABLE advice (max 3-4 sentences, plain text, no markdown, no asterisks):\n\
             1. What does this mean for the user's positions right now?\n\
             2. A concrete recommendation: BUY / HOLD / WAIT / TAKE PROFIT — and at what specific price level.\n\
             3. The POSITION table above is ground truth computed by code: copy its ABOVE / BELOW / AT labels and percentages EXACTLY. Never recalculate them differently and never invert above into below. A coin marked ABOVE is above the user's average entry; marked BELOW is below it.\n\
             4. Tie the advice to those exact labels and the user's goals. Never claim an asset is the only one below average when the table shows other assets BELOW. Do not say a goal for all assets dropped sharply is met unless every asset meets it.\n\
             5. If the table marks an asset BELOW average entry, never say it is still above or still ~15% above the average. If you recommend WAIT, give the lower price to act at and do not also tell the user to BUY now at the current price.\n\
             6. If no action is needed, say \"No action needed\" explicitly and explain why using the exact label.\n\
             Never answer with only a market description — always end with a concrete recommendation.",
            chrono::Utc::now().format("%Y-%m-%d %H:%M UTC"),
            prompt_context,
            portfolio_context,
            price_context,
            memory_context
        );
        // `sqlite` is optional in some deployments; never panic on a missing
        // store — just skip the AI narration layer.
        if let Some(sqlite) = cmc.sqlite() {
            crate::crypto::ai::pools::background_gate(std::time::Duration::from_secs(20)).await;
            if let Ok(comment) = crate::crypto::ai::pipeline::call_with_critic(
                &req_client,
                &config.gemini_api_key,
                &prompt,
                None,
                false,
                true,
                sqlite,
            )
            .await
            {
                if !comment.is_empty() {
                    // The model sometimes ignores "no markdown" and returns
                    // `**WAIT.**` / `_Gen: ..._`. Convert instead of escaping,
                    // so it renders as bold/italic rather than literal markup.
                    let rendered = crate::format::model_output_to_html(comment.trim());
                    combined_msg.push_str(&format!("\n\n🤖 <b>AI Advice:</b>\n{}", rendered));
                }
            }
        }
    }

    crate::bot::outbound::record(user_id, "price_alert", &combined_msg);
    if let Err(e) = bot
        .send_message(ChatId(user_id as i64), &combined_msg)
        .parse_mode(teloxide::types::ParseMode::Html)
        .await
    {
        let msg = e.to_string();
        if msg.contains("Forbidden") {
            // Recipient can't be messaged (blocked the bot, or the "user" is
            // actually another bot). Disable their alerts once so we stop
            // retrying and spamming ERROR every cycle instead of forever.
            store.write(user_id, |p| {
                for r in &mut p.alerts {
                    r.enabled = false;
                }
            });
            warn!("Disabled alerts for {user_id}: bot cannot message this chat: {msg}");
        } else {
            error!("Failed to send batched alert to {user_id}: {msg}");
        }
    } else {
        // Mark all fired + reset counters
        store.write(user_id, |p| {
            for (rule, quote) in &triggered {
                if let Some(r) = p.alerts.iter_mut().find(|r| r.id == rule.id) {
                    r.last_fired = Some(Utc::now());
                    r.consecutive_triggers = 0;
                    r.last_fired_price = Some(quote.price_usd);
                }
            }
        });
    }

    Ok(())
}

fn is_quiet_hour(store: &Store, user_id: u64) -> bool {
    store.read(user_id, |p| {
        p.settings.in_quiet_hours(p.settings.local_hour())
    })
}

fn build_alert_message(rule: &crate::models::AlertRule, quote: &crate::models::CmcQuote) -> String {
    use crate::models::AlertCondition;

    let esc_threshold = html_escape(&rule.threshold.to_string());
    let esc_price = html_escape(&fmt_price(quote.price_usd));
    let esc_period = html_escape(
        &rule
            .period
            .as_ref()
            .map(|p| p.to_string())
            .unwrap_or_else(|| "24h".to_string()),
    );

    let detail = match rule.condition {
        AlertCondition::PriceBelow => format!(
            "Price dropped below <b>{}</b>\nCurrent: <b>{}</b>",
            esc_threshold, esc_price
        ),
        AlertCondition::PriceAbove => format!(
            "Price rose above <b>{}</b>\nCurrent: <b>{}</b>",
            esc_threshold, esc_price
        ),
        AlertCondition::DropPercent => {
            let actual = rules::period_change(quote, rule.period.as_ref()).abs();
            let esc_actual = html_escape(&format!("{:.2}", actual));
            format!(
                "Dropped <b>{}%</b> over {} (threshold: {}%)\nCurrent price: <b>{}</b>",
                esc_actual, esc_period, esc_threshold, esc_price
            )
        }
        AlertCondition::RisePercent => {
            let actual = rules::period_change(quote, rule.period.as_ref()).abs();
            let esc_actual = html_escape(&format!("{:.2}", actual));
            format!(
                "Rose <b>{}%</b> over {} (threshold: {}%)\nCurrent price: <b>{}</b>",
                esc_actual, esc_period, esc_threshold, esc_price
            )
        }
    };

    let label = rule
        .label
        .as_deref()
        .map(|l| format!(" — {}", html_escape(l)))
        .unwrap_or_default();

    format!(
        "🔔 <b>Alert #{} — {}</b>{}\n\n{}",
        rule.id,
        html_escape(&rule.symbol),
        label,
        detail
    )
}

/// Plain-text, HTML-free version of `build_alert_message` — used as the
/// prompt context for the AI advice call so the model sees clean facts
/// (e.g. `ETH dropped 5.02% over 7d (threshold: 5%), current price: $2395.94`).
fn plain_detail(rule: &crate::models::AlertRule, quote: &crate::models::CmcQuote) -> String {
    use crate::models::AlertCondition;

    let period = rule
        .period
        .as_ref()
        .map(|p| p.to_string())
        .unwrap_or_else(|| "24h".to_string());

    let detail = match rule.condition {
        AlertCondition::PriceBelow => format!(
            "{} price dropped below {} (current: {})",
            rule.symbol,
            fmt_price(rule.threshold),
            fmt_price(quote.price_usd)
        ),
        AlertCondition::PriceAbove => format!(
            "{} price rose above {} (current: {})",
            rule.symbol,
            fmt_price(rule.threshold),
            fmt_price(quote.price_usd)
        ),
        AlertCondition::DropPercent => {
            let actual = rules::period_change(quote, rule.period.as_ref()).abs();
            format!(
                "{} dropped {:.2}% over {} (threshold: {}%), current price: {}",
                rule.symbol,
                actual,
                period,
                rule.threshold,
                fmt_price(quote.price_usd)
            )
        }
        AlertCondition::RisePercent => {
            let actual = rules::period_change(quote, rule.period.as_ref()).abs();
            format!(
                "{} rose {:.2}% over {} (threshold: {}%), current price: {}",
                rule.symbol,
                actual,
                period,
                rule.threshold,
                fmt_price(quote.price_usd)
            )
        }
    };

    let label = rule
        .label
        .as_deref()
        .map(|l| format!(" ({})", l))
        .unwrap_or_default();

    format!("Alert #{} — {}{}: {}", rule.id, rule.symbol, label, detail)
}

/// Builds the (portfolio, memory) context pair for the AI advice prompt:
/// the user's current holdings with average entry prices, plus their standing
/// memos and active goals — so the model can tie the alert to the user's
/// actual positions instead of describing the market in a vacuum.
pub(crate) fn build_user_context(store: &Store, user_id: u64) -> (String, String) {
    let portfolio_context = store.read(user_id, |p| {
        if p.holdings.is_empty() && p.purchases.is_empty() {
            return "Portfolio is empty.".to_string();
        }
        let holdings_by_sym = p.holdings_by_symbol();
        let mut lines = vec![format!(
            "Total invested: ${}",
            crate::format::format_thousands(p.total_invested_usd(), 2)
        )];
        for (sym, amt) in &holdings_by_sym {
            let avg = p
                .avg_buy_price(sym)
                .map(|a| format!("avg buy: ${}", crate::format::format_thousands(a, 2)))
                .unwrap_or_default();
            lines.push(format!("• {sym}: {amt:.6} ({avg})"));
        }
        lines.join("\n")
    });

    let memory_context = store.read(user_id, |p| {
        let memos = p
            .memos
            .iter()
            .map(|m| format!("- USER INSTRUCTION (binding): {}", m.text))
            .collect::<Vec<_>>()
            .join("\n");
        let goals = p
            .goals
            .iter()
            .filter(|g| g.active && !g.done)
            .map(|g| {
                format!(
                    "- ACTIVE GOAL #{} (condition to monitor — NOT a current fact): {} (set {})",
                    g.id,
                    g.text,
                    g.created_at.format("%Y-%m-%d")
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let mut parts = Vec::new();
        if !memos.is_empty() {
            parts.push(format!(
                "USER'S OWN DECISIONS AND INSTRUCTIONS (binding — always follow them):\n{}",
                memos
            ));
        }
        if !goals.is_empty() {
            parts.push(format!("USER'S ACTIVE GOALS:\n{}", goals));
        }
        parts.push(
            "IMPORTANT: AI's own past recommendations are NOT user decisions. Only the memos and \
             goals above reflect the user's actual choices. Never claim the user decided something \
             unless it is written here."
                .to_string(),
        );
        parts.join("\n\n")
    });

    (portfolio_context, memory_context)
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// One row of the deterministic position-vs-live-price table fed to the alert
/// advice prompt.
#[derive(Debug, Clone)]
pub(crate) struct PositionRow {
    pub symbol: String,
    pub amount: Option<f64>,
    pub avg_entry: Option<f64>,
    pub live_price: Option<f64>,
    pub triggered: bool,
}

/// Render the position-vs-live-price table. Every comparison (ABOVE / BELOW /
/// AT, diff and percentage) is computed here, deterministically, so the model
/// cannot invert it or recompute it wrong.
pub(crate) fn format_position_table(rows: &[PositionRow]) -> String {
    let mut out = String::from(
        "POSITION VS LIVE PRICE (deterministic ground truth computed by code — copy the ABOVE/BELOW/AT labels and percentages EXACTLY; NEVER recalculate differently or invert them):",
    );
    for row in rows {
        let sym = &row.symbol;
        let triggered = if row.triggered {
            " [TRIGGERED ALERT]"
        } else {
            ""
        };
        let live_valid = row
            .live_price
            .map(|l| l.is_finite() && l > 0.0)
            .unwrap_or(false);
        let avg_valid = row
            .avg_entry
            .map(|a| a.is_finite() && a > 0.0)
            .unwrap_or(false);
        let live_txt = match row.live_price {
            Some(p) if p.is_finite() && p > 0.0 => fmt_price(p),
            _ => "unavailable".to_string(),
        };
        let avg_txt = match row.avg_entry {
            Some(a) if a.is_finite() && a > 0.0 => fmt_price(a),
            _ => "unavailable".to_string(),
        };
        let amt_txt = match row.amount {
            Some(a) if a.is_finite() => format!("{a:.6} {sym}"),
            _ => "not held".to_string(),
        };

        let line = if live_valid && avg_valid {
            let live = row.live_price.unwrap();
            let avg = row.avg_entry.unwrap();
            let diff = live - avg;
            let pct = diff / avg * 100.0;
            let sign = if diff < 0.0 { "-" } else { "+" };
            let diff_txt = format!("{sign}${}", crate::format::format_thousands(diff.abs(), 2));
            let label = if pct.abs() < 0.05 {
                "AT average entry (0.0%)".to_string()
            } else if pct > 0.0 {
                format!("ABOVE average entry by {:.1}%", pct)
            } else {
                format!("BELOW average entry by {:.1}%", pct.abs())
            };
            format!(
                "\u{2022} {sym}: {amt_txt} | avg entry {avg_txt} | live {live_txt} | diff {diff_txt} ({}) -> {label}{triggered}",
                fmt_pct_signed(pct, 1)
            )
        } else if row.amount.is_none() && !avg_valid {
            format!(
                "\u{2022} {sym}: {amt_txt} | avg entry {avg_txt} | live {live_txt} -> NOT IN PORTFOLIO (no average entry){triggered}"
            )
        } else if !avg_valid {
            format!(
                "\u{2022} {sym}: {amt_txt} | avg entry {avg_txt} | live {live_txt} -> CANNOT COMPARE (average entry unavailable){triggered}"
            )
        } else {
            format!(
                "\u{2022} {sym}: {amt_txt} | avg entry {avg_txt} | live {live_txt} -> CANNOT COMPARE (live price unavailable){triggered}"
            )
        };
        out.push('\n');
        out.push_str(&line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(
        sym: &str,
        amount: Option<f64>,
        avg: Option<f64>,
        live: Option<f64>,
        triggered: bool,
    ) -> PositionRow {
        PositionRow {
            symbol: sym.to_string(),
            amount,
            avg_entry: avg,
            live_price: live,
            triggered,
        }
    }

    #[test]
    fn position_table_labels_above_below_and_at() {
        let rows = vec![
            row("BTC", Some(0.021), Some(47_156.58), Some(42_637.99), true),
            row("ETH", Some(2.23), Some(1_605.98), Some(1_309.76), false),
            row("SOL", Some(23.45), Some(53.92), Some(53.93), false),
        ];
        let table = format_position_table(&rows);
        assert!(table.contains("POSITION VS LIVE PRICE"));
        assert!(table.contains("• BTC: 0.021000 BTC | avg entry $47,156.58 | live $42,637.99 | diff -$4,518.59 (-9.6%) -> BELOW average entry by 9.6% [TRIGGERED ALERT]"));
        assert!(table.contains("• ETH: 2.230000 ETH | avg entry $1,605.98 | live $1,309.76 | diff -$296.22 (-18.4%) -> BELOW average entry by 18.4%"));
        assert!(table.contains("• SOL: 23.450000 SOL"));
        assert!(table.contains("-> AT average entry (0.0%)"));
    }

    #[test]
    fn position_table_marks_unknown_and_not_in_portfolio() {
        let rows = vec![
            row("LINK", Some(85.18), Some(6.74), None, false),
            row("ADA", None, None, Some(0.5), false),
            row("DOGE", Some(100.0), None, Some(0.12), false),
        ];
        let table = format_position_table(&rows);
        assert!(table.contains("• LINK: 85.180000 LINK | avg entry $6.7400 | live unavailable -> CANNOT COMPARE (live price unavailable)"));
        assert!(table.contains("• ADA: not held | avg entry unavailable | live $0.500000 -> NOT IN PORTFOLIO (no average entry)"));
        assert!(table.contains("• DOGE: 100.000000 DOGE | avg entry unavailable | live $0.120000 -> CANNOT COMPARE (average entry unavailable)"));
    }
}
