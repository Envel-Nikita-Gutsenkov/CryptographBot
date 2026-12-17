//! Agentic web research for `/ask`.
//!
//! Instead of a cheap planner deciding what to search and a summarizer
//! distilling the results into one blob, the *main* model (CommandCode) drives
//! the research itself: it sees the full context, decides whether live data is
//! needed, can issue `SEARCH` / `OPEN` / `QUOTES` tool lines across several
//! rounds, read the observations, and then write the final answer. Every stage
//! is bounded by an absolute deadline derived from the `/ask` network budget so
//! the pipeline can always fall back to the local answer.

use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::Client;
use tokio::sync::mpsc::UnboundedSender;

use crate::crypto::ai::{
    commandcode::{self, Purpose},
    search::{
        self,
        tool_call::{
            format_agent_search_observation, get_agent_search_instructions, parse_agent_tool_calls,
            strip_agent_tool_lines, AgentToolCalls,
        },
        BudgetManager, SearchBudget,
    },
};
use crate::crypto::CryptoClient;
use crate::models::CmcQuote;

/// Final answer produced by the agent after zero or more research rounds.
pub(crate) struct AgentOutcome {
    pub answer: String,
    pub model: String,
}

/// Maximum number of tool-execution rounds (the final answer is not a round).
const MAX_TOOL_ROUNDS: usize = 3;
/// Characters kept from the research transcript (newest tail wins).
const TRANSCRIPT_MAX_CHARS: usize = 12_000;

/// Run the agentic research loop. Returns `None` when the agent cannot or did
/// not produce an answer; the caller then falls back to the regular pipeline.
pub(crate) async fn run_agent_research(
    client: &Client,
    cmc: &Arc<CryptoClient>,
    question: &str,
    base_prompt: &str,
    local_only: bool,
    progress_tx: Option<&UnboundedSender<String>>,
    ask_remaining: &(dyn Fn() -> Duration + Send + Sync),
) -> Option<AgentOutcome> {
    if !commandcode::is_configured() {
        return None;
    }
    let total = ask_remaining();
    // Keep ~45s for the regular answer / local fallback, and never spend more
    // than 90s on agent research even when there is plenty of budget.
    let cap = total
        .saturating_sub(Duration::from_secs(45))
        .min(Duration::from_secs(90));
    if cap < Duration::from_secs(10) {
        return None;
    }
    let deadline = Instant::now() + cap;
    let left = || deadline.saturating_duration_since(Instant::now());

    let default_timeout = search::fetch::search_timeout_secs();
    let instructions = get_agent_search_instructions(default_timeout);
    // One budget manager for the whole run so repeated rounds cannot bypass the
    // per-provider call caps.
    let budget_mgr = BudgetManager::new(SearchBudget::new());
    let mut transcript = String::new();
    let mut step = 0usize;

    for round in 0..MAX_TOOL_ROUNDS {
        // Need enough time for the model call AND a final answer afterwards.
        if left() < Duration::from_secs(22) {
            break;
        }
        let call_budget = left()
            .saturating_sub(Duration::from_secs(18))
            .min(Duration::from_secs(20));
        if call_budget < Duration::from_secs(5) {
            break;
        }
        let turn_instruction = if transcript.trim().is_empty() {
            "Decide whether you need live data. If you need tools, output ONLY tool lines \
             (SEARCH/OPEN/QUOTES). Otherwise answer the user's question directly in their \
             language based on the context above."
        } else {
            "Using the TOOL OBSERVATIONS above, either issue more tool lines (ONLY tool lines, \
             max 3 SEARCH / 2 OPEN / 8 QUOTES) or write the final answer now in the user's \
             language. Do not include tool lines in the final answer."
        };
        let prompt = format!(
            "{base_prompt}\n\n=== AGENT RESEARCH MODE ===\n{instructions}\n\n=== RESEARCH TRANSCRIPT ===\n{transcript}\n\n{turn_instruction}"
        );
        if let Some(tx) = progress_tx {
            let _ = tx.send(format!(
                "\u{1f9e0} Research step {}/{}…",
                round + 1,
                MAX_TOOL_ROUNDS
            ));
        }
        tracing::info!(
            "Ask agent: step {} (budget {}s, transcript {} chars)",
            round + 1,
            call_budget.as_secs(),
            transcript.len()
        );
        let comp = match tokio::time::timeout(
            call_budget,
            commandcode::complete(Purpose::Ask, &prompt, None),
        )
        .await
        {
            Ok(Ok(comp)) => comp,
            Ok(Err(e)) => {
                tracing::warn!(
                    "Ask agent: step {} failed ({})",
                    round + 1,
                    crate::format::redact_secrets(&e.to_string())
                );
                if transcript.trim().is_empty() {
                    return None;
                }
                break;
            }
            Err(_) => {
                tracing::warn!(
                    "Ask agent: step {} timed out after {}s",
                    round + 1,
                    call_budget.as_secs()
                );
                if transcript.trim().is_empty() {
                    return None;
                }
                break;
            }
        };
        tracing::info!(
            "Ask agent: step {} answered via {} ({} tokens, {} cached)",
            round + 1,
            comp.model,
            comp.tokens,
            comp.cached_tokens
        );

        let calls = parse_agent_tool_calls(&comp.text, default_timeout);
        if calls.is_empty() {
            let answer = strip_agent_tool_lines(&comp.text).trim().to_string();
            if !answer.is_empty() {
                return Some(AgentOutcome {
                    answer,
                    model: comp.model,
                });
            }
            break;
        }

        // Tools requested — make sure there is room to run them and still finish.
        if left() < Duration::from_secs(20) {
            break;
        }
        step += 1;
        let observations = execute_tools(
            client,
            cmc,
            &budget_mgr,
            &calls,
            question,
            local_only,
            progress_tx,
        )
        .await;
        transcript = append_transcript(&transcript, step, &comp.text, &observations);
    }

    // Forced final answer: no more tool lines allowed.
    if left() < Duration::from_secs(3) {
        tracing::warn!(
            "Ask agent: no time left for final answer ({}s)",
            left().as_secs()
        );
        return None;
    }
    let final_budget = left()
        .saturating_sub(Duration::from_secs(2))
        .min(Duration::from_secs(20));
    if final_budget < Duration::from_secs(3) {
        return None;
    }
    let final_instruction = "No more tool calls are allowed. Write the final answer now for the \
        user in their language using the gathered observations and the context above. Do not \
        output tool lines.";
    let prompt = format!(
        "{base_prompt}\n\n=== AGENT RESEARCH MODE ===\n{instructions}\n\n=== RESEARCH TRANSCRIPT ===\n{transcript}\n\n{final_instruction}"
    );
    if let Some(tx) = progress_tx {
        let _ = tx.send("\u{270d}\u{fe0f} Writing final answer…".to_string());
    }
    match tokio::time::timeout(
        final_budget,
        commandcode::complete(Purpose::Ask, &prompt, None),
    )
    .await
    {
        Ok(Ok(comp)) => {
            let answer = strip_agent_tool_lines(&comp.text).trim().to_string();
            if answer.is_empty() {
                tracing::warn!("Ask agent: final answer was empty");
                None
            } else {
                Some(AgentOutcome {
                    answer,
                    model: comp.model,
                })
            }
        }
        Ok(Err(e)) => {
            tracing::warn!(
                "Ask agent: final answer failed ({})",
                crate::format::redact_secrets(&e.to_string())
            );
            None
        }
        Err(_) => {
            tracing::warn!(
                "Ask agent: final answer timed out after {}s",
                final_budget.as_secs()
            );
            None
        }
    }
}

/// Execute the three tool groups concurrently and format them as observations.
/// Failures in one group never abort the others.
async fn execute_tools(
    client: &Client,
    cmc: &Arc<CryptoClient>,
    budget_mgr: &BudgetManager,
    calls: &AgentToolCalls,
    user_question: &str,
    local_only: bool,
    progress_tx: Option<&UnboundedSender<String>>,
) -> String {
    let searches = async {
        let futures = calls.searches.iter().map(|q| async move {
            if let Some(tx) = progress_tx {
                let _ = tx.send(format!("\u{1f50d} Searching: {q}"));
            }
            let obs = match tokio::time::timeout(
                Duration::from_secs(13),
                search::search_dispatch(client, budget_mgr, q, local_only),
            )
            .await
            {
                Ok(results) => format_agent_search_observation(q, &results),
                Err(_) => format!("SEARCH [{q}] -> timed out"),
            };
            clip_chars(&obs, 1500)
        });
        futures::future::join_all(futures)
            .await
            .into_iter()
            .filter(|part| !part.trim().is_empty())
            .collect::<Vec<String>>()
            .join("\n\n")
    };

    let opens = async {
        let futures = calls.opens.iter().map(|open| async move {
            if let Some(tx) = progress_tx {
                let _ = tx.send(format!("\u{1f4c4} Opening: {}", open.url));
            }
            let q = open.question.as_deref().unwrap_or(user_question);
            let timeout_secs = open.timeout_secs.clamp(5, 10);
            let obs = match tokio::time::timeout(
                Duration::from_secs(13),
                search::open_page(client, &open.url, Some(q), timeout_secs, 3000, local_only),
            )
            .await
            {
                Ok(Ok(text)) => format!("OPEN [{}] ->\n{}", open.url, text.trim()),
                Ok(Err(reason)) => format!("OPEN [{}] -> failed: {reason}", open.url),
                Err(_) => format!("OPEN [{}] -> timed out", open.url),
            };
            clip_chars(&obs, 2200)
        });
        futures::future::join_all(futures)
            .await
            .into_iter()
            .filter(|part| !part.trim().is_empty())
            .collect::<Vec<String>>()
            .join("\n\n")
    };

    let quotes = async {
        if calls.quotes.is_empty() {
            return String::new();
        }
        if let Some(tx) = progress_tx {
            let _ = tx.send(format!(
                "\u{1f4b5} Live quotes: {}",
                calls.quotes.join(", ")
            ));
        }
        let refs: Vec<&str> = calls.quotes.iter().map(|s| s.as_str()).collect();
        match tokio::time::timeout(Duration::from_secs(8), cmc.get_quotes(&refs)).await {
            Ok(Ok(list)) => clip_chars(&format_quotes_observation(&calls.quotes, &list), 800),
            Ok(Err(e)) => format!(
                "QUOTES [{}] -> unavailable: {}",
                calls.quotes.join(", "),
                crate::format::redact_secrets(&e.to_string())
            ),
            Err(_) => format!("QUOTES [{}] -> timed out", calls.quotes.join(", ")),
        }
    };

    let (s, o, q) = tokio::join!(searches, opens, quotes);
    let mut sections: Vec<String> = Vec::new();
    if !s.trim().is_empty() {
        sections.push(s);
    }
    if !o.trim().is_empty() {
        sections.push(o);
    }
    if !q.trim().is_empty() {
        sections.push(q);
    }
    clip_chars(&sections.join("\n\n"), 7000)
}

/// Format a live-quote observation for the agent. Deterministic and testable.
pub(crate) fn format_quotes_observation(symbols: &[String], quotes: &[CmcQuote]) -> String {
    let mut out = format!("QUOTES [{}] ->", symbols.join(", "));
    for sym in symbols {
        let found = quotes.iter().find(|q| q.symbol.eq_ignore_ascii_case(sym));
        match found {
            Some(q) => {
                let pct = |v: Option<f64>| match v {
                    Some(x) => crate::format::fmt_pct_signed(x, 1),
                    None => "N/A".to_string(),
                };
                out.push_str(&format!(
                    "\n\u{2022} {}: {} (24h {}, 7d {}, 30d {})",
                    q.symbol,
                    crate::format::fmt_price(q.price_usd),
                    pct(q.change_24h),
                    pct(q.change_7d),
                    pct(q.change_30d),
                ));
            }
            None => out.push_str(&format!("\n\u{2022} {sym}: price unavailable")),
        }
    }
    out
}

/// Append one research step to the transcript and keep the newest tail within
/// [`TRANSCRIPT_MAX_CHARS`].
pub(crate) fn append_transcript(
    transcript: &str,
    step: usize,
    model_text: &str,
    observations: &str,
) -> String {
    let entry = format!(
        "RESEARCH STEP {step}:\nMODEL TOOL REQUEST:\n{}\nTOOL OBSERVATIONS:\n{}",
        clip_chars(model_text.trim(), 900),
        clip_chars(observations.trim(), 6500),
    );
    let combined = if transcript.trim().is_empty() {
        entry
    } else {
        format!("{}\n\n{}", transcript.trim_end(), entry)
    };
    let count = combined.chars().count();
    if count <= TRANSCRIPT_MAX_CHARS {
        combined
    } else {
        let skip = count - TRANSCRIPT_MAX_CHARS;
        combined.chars().skip(skip).collect()
    }
}

/// UTF-8-safe character clip with an ellipsis marker.
fn clip_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quote(
        sym: &str,
        price: f64,
        d24: Option<f64>,
        d7: Option<f64>,
        d30: Option<f64>,
    ) -> CmcQuote {
        CmcQuote {
            symbol: sym.to_string(),
            name: sym.to_string(),
            price_usd: price,
            market_cap: 0.0,
            volume_24h: 0.0,
            change_1h: None,
            change_24h: d24,
            change_7d: d7,
            change_30d: d30,
            change_90d: None,
            change_365d: None,
            change_730d: None,
            ath: None,
            ath_change_percentage: None,
            high_24h: None,
            low_24h: None,
            rank: 1,
            circulating_supply: 0.0,
            last_updated: chrono::Utc::now(),
            anomaly_warning: None,
        }
    }

    #[test]
    fn quotes_observation_formats_values_missing_and_unknown() {
        let quotes = vec![quote("BTC", 44_000.0, Some(-1.5), Some(2.25), None)];
        let syms = vec!["btc".to_string(), "ETH".to_string()];
        let out = format_quotes_observation(&syms, &quotes);
        assert!(out.starts_with("QUOTES [btc, ETH] ->"));
        assert!(out.contains("\u{2022} BTC: $44,000.00 (24h -1.5%, 7d +2.3%, 30d N/A)"));
        assert!(out.contains("\u{2022} ETH: price unavailable"));
    }

    #[test]
    fn transcript_caps_keep_newest_tail() {
        let mut t = String::new();
        for i in 1..=10 {
            t = append_transcript(&t, i, "REQUEST", &"x".repeat(3000));
        }
        assert!(t.chars().count() <= TRANSCRIPT_MAX_CHARS);
        assert!(t.contains("RESEARCH STEP 10"));
        assert!(!t.contains("RESEARCH STEP 1:"));
    }
}
