//! `execute_ask_pipeline` — the /ask orchestration: detect symbols, build the
//! portfolio + market + news + memory context, run the web-search planner,
//! call the generator/critic, and persist the Q/A pair for multi-turn dialogue.
//!
//! Heavy lifting lives in the sibling modules (`market`, `news`, `search`,
//! `reflect`) so each file stays under 600 lines. Every stage is bounded by a
//! timeout; the whole pipeline is additionally wrapped in a 180s cap by the
//! entry points in `mod.rs`.

use std::sync::Arc;

use crate::{
    config::Config,
    crypto::{
        ai::prompts::{
            build_ask_prompt, build_ask_prompt_with_budget, ASK_CC_PROMPT_CHAR_BUDGET,
            ASK_POOL_PROMPT_CHAR_BUDGET,
        },
        CryptoClient,
    },
    db::Store,
};

use super::{
    format_thread_context, format_thread_context_with_limit,
    market::build_market_data,
    news::build_news_context,
    reflect::{needs_reflection, reflect_and_refine},
    search::{
        fallback_search_queries, fetch_and_summarize, is_echo_query, is_local_only_question,
        is_low_value_query, plan_web_search, PlanDecision,
    },
    THREAD_MSG_CHARS_CC,
};

/// Absolute budget (measured from the very start of `execute_ask_pipeline`) for
/// every stage that can touch the network: context gathering, generators,
/// critic and the optional reflection pass.
///
/// Everything here plus [`ASK_LOCAL_RESERVE_SECS`] must fit inside
/// [`ASK_OUTER_TIMEOUT_SECS`], otherwise the outer timeout fires while the
/// deterministic fallback is still running and the user sees a failure.
/// `budget_chain_fits_outer_timeout` asserts the sum.
const ASK_NET_BUDGET_SECS: u64 = 135;

/// Time kept back at the end for the deterministic (no-AI) answer. It builds
/// up to four local forecasts with an 8s cap each, so 40s is enough even in the
/// worst case, and 135 + 40 = 175 < 180.
const ASK_LOCAL_RESERVE_SECS: u64 = 40;

/// Hard cap on the first generator+critic call (useful answers normally land
/// in 20–40s; anything past 90s is a stuck provider).
const ASK_FIRST_CALL_SECS: u64 = 90;

/// Reflection is only worth starting when at least this much budget is left;
/// otherwise it would just burn the reserve the local answer needs.
const ASK_MIN_REFLECT_SECS: u64 = 20;

/// Upper bound on the optional reflection pass. It always uses the *smaller*
/// of this and the budget actually remaining at that moment.
const ASK_REFLECT_CAP_SECS: u64 = 60;

/// Cap for the high-priority CommandCode attempt inside the first-call budget.
/// It leaves enough of `ASK_FIRST_CALL_SECS` for the historical pool to answer
/// if the paid path fails.
const ASK_CC_FIRST_SECS: u64 = 60;

/// Slice of a budget: never more than what is left, never more than `cap_secs`.
fn budget_slice(remaining: std::time::Duration, cap_secs: u64) -> std::time::Duration {
    std::cmp::min(remaining, std::time::Duration::from_secs(cap_secs))
}

pub async fn execute_ask_pipeline(
    question: &str,
    user_id: u64,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    config: Arc<Config>,
    sqlite: Arc<crate::db::SqliteStore>,
    progress_tx: Option<tokio::sync::mpsc::UnboundedSender<String>>,
    reply_context: Option<String>,
) -> anyhow::Result<String> {
    // Extract mentioned symbols from the question
    let name_to_sym = [
        ("bitcoin", "BTC"),
        ("ethereum", "ETH"),
        ("ether", "ETH"),
        ("solana", "SOL"),
        ("sol", "SOL"),
        ("chainlink", "LINK"),
        ("link", "LINK"),
        ("cardano", "ADA"),
        ("ada", "ADA"),
        ("ripple", "XRP"),
        ("xrp", "XRP"),
        ("polkadot", "DOT"),
        ("dot", "DOT"),
        ("dogecoin", "DOGE"),
        ("doge", "DOGE"),
        ("shiba", "SHIB"),
        ("shib", "SHIB"),
        ("avalanche", "AVAX"),
        ("avax", "AVAX"),
        ("polygon", "MATIC"),
        ("matic", "MATIC"),
        ("toncoin", "TON"),
        ("ton", "TON"),
        ("tron", "TRX"),
        ("trx", "TRX"),
        ("litecoin", "LTC"),
        ("ltc", "LTC"),
        ("near", "NEAR"),
        ("uniswap", "UNI"),
        ("uni", "UNI"),
        ("cosmos", "ATOM"),
        ("atom", "ATOM"),
        ("stellar", "XLM"),
        ("xlm", "XLM"),
        ("algorand", "ALGO"),
        ("algo", "ALGO"),
        ("fantom", "FTM"),
        ("ftm", "FTM"),
        ("optimism", "OP"),
        ("op", "OP"),
        ("arbitrum", "ARB"),
        ("arb", "ARB"),
        ("sui", "SUI"),
        ("aptos", "APT"),
        ("apt", "APT"),
    ];

    let question_lower = question.to_lowercase();
    // Absolute deadline for the whole request, anchored at the entry point so
    // slow context gathering (news / web search) cannot push the later stages
    // past the outer timeout.
    let ask_started = std::time::Instant::now();
    let ask_deadline = ask_started + std::time::Duration::from_secs(ASK_NET_BUDGET_SECS);
    let remaining = move || {
        ask_deadline
            .saturating_duration_since(std::time::Instant::now())
            .max(std::time::Duration::from_millis(1))
    };
    let mut detected = std::collections::HashSet::new();
    let words: Vec<String> = question
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect();

    let is_sym = |word: &str| {
        word.len() >= 2
            && word.len() <= 10
            && word
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    };

    let is_ondo = |word: &str| {
        if word.len() >= 5 && word.len() <= 7 && word.ends_with("on") {
            let base = &word[..word.len() - 2];
            base.chars().all(|c| c.is_ascii_uppercase())
        } else {
            false
        }
    };

    for word in &words {
        let word_lower = word.to_lowercase();
        for &(name, sym) in &name_to_sym {
            if word_lower == name || word_lower == sym.to_lowercase() {
                detected.insert(sym.to_string());
            }
        }
        if is_sym(word) || is_ondo(word) {
            detected.insert(word.to_uppercase());
        }
    }

    // Build portfolio context (detailed for /ask)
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

    // Fetch live market data for portfolio symbols + detected symbols
    let portfolio_symbols: Vec<String> =
        store.read(user_id, |p| p.holdings_by_symbol().into_keys().collect());
    let mut symbols = portfolio_symbols.clone();
    for sym in detected.clone() {
        if !symbols.contains(&sym) {
            symbols.push(sym);
        }
    }
    for sym in [
        "BTC".to_string(),
        "ETH".to_string(),
        "SOL".to_string(),
        "LINK".to_string(),
    ] {
        if !symbols.contains(&sym) {
            symbols.push(sym);
        }
    }

    // Live market data + local memory blocks + deterministic strategy layer.
    // All network fetches and sync DB opens inside are hard-bounded, so this
    // can degrade to a thin block but never hang the pipeline.
    let market_data = build_market_data(
        question,
        user_id,
        &store,
        &cmc,
        &sqlite,
        &symbols,
        &portfolio_context,
        progress_tx.as_ref(),
    )
    .await;

    // News context: cached summaries first, on-demand MoE fallback.
    let news_context = build_news_context(
        &question_lower,
        &symbols,
        &portfolio_symbols,
        &sqlite,
        &cmc,
        &market_data,
        progress_tx.as_ref(),
    )
    .await;

    // Upcoming key dates (FOMC/CPI/expiry…). Bounded network call inside; an
    // unreachable feed degrades to locally computed crypto dates.
    let calendar_context = crate::crypto::calendar::context_block(7).await;

    let current_date = chrono::Utc::now().format("%Y-%m-%d").to_string();

    // Load cached market intelligence from SQLite — TTL: 1h (refreshed every 30min by worker)
    let mut market_intel_parts: Vec<String> = Vec::new();
    if let Ok(Some(btc_net)) = sqlite.get_macro_summary("BTC_NETWORK", 1).await {
        market_intel_parts.push(format!("BTC Network Health:\n{btc_net}"));
    }
    if let Ok(Some(deriv)) = sqlite.get_macro_summary("DERIVATIVES", 1).await {
        market_intel_parts.push(format!("Derivatives Sentiment:\n{deriv}"));
    }
    if let Ok(Some(global)) = sqlite.get_macro_summary("GLOBAL", 25).await {
        market_intel_parts.push(format!("Macro Cycle Context:\n{global}"));
    }
    let market_intel_context = market_intel_parts.join("\n\n");

    // Scenario override: deterministic macro/derivatives intel for tests.
    let market_intel_context = if let Some(i) =
        crate::crypto::ai::scenario::active_scenario().and_then(|s| s.intel_context())
    {
        i
    } else {
        market_intel_context
    };

    // AI memory: the user's standing notes and active goals — the model must
    // always respect them when answering (e.g. fixed investment size, coins on
    // hold). Phase E: explicitly separate the user's OWN decisions from the
    // AI's past recommendations so the model never claims the user decided
    // something it merely suggested (the "вы решили не докупать BTC" bug).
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
             unless it is written here. Active goals are conditions the user wants monitored, not \
             current price facts: a goal like \"buy ETH, SOL, LINK when below average\" does NOT \
             mean those coins are below average now. Current above/below-average status comes ONLY \
             from the live PORTFOLIO P&L labels and the deterministic \"vs average\" membership line."
                .to_string(),
        );
        parts.join("\n\n")
    });
    let preferred_lang = store.read(user_id, |p| p.settings.preferred_language.clone());

    // Active dialogue thread: name + a bounded window of recent exchanges.
    // This is the "economical memory zone" — coherent without the whole blob.
    // Loaded before the research stage because the agent base prompt needs it.
    let (thread_name, thread_history) = sqlite
        .load_thread_context(user_id, crate::db::threads::THREAD_PROMPT_EXCHANGES)
        .await
        .unwrap_or_else(|_| {
            (
                crate::db::threads::DEFAULT_THREAD_NAME.to_string(),
                Vec::new(),
            )
        });
    let ask_history_str = format_thread_context(&thread_name, &thread_history);
    let cc_history_str =
        format_thread_context_with_limit(&thread_name, &thread_history, THREAD_MSG_CHARS_CC);
    // One CommandCode session id per conversation thread: the gateway reuses
    // its prompt cache across requests carrying the same session id, and the
    // header is mandatory on the Provider API from 2026-12-23.
    let ask_session_id =
        crate::crypto::ai::commandcode::conversation_session_id(
            "ask",
            &format!("{user_id}:{thread_name}"),
        );

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(60))
        .use_rustls_tls()
        .build()?;
    let mut web_search_context = String::new();
    // Prod /ask keeps the full provider chain (Brave/DuckDuckGo/Bing -> Local);
    // set CRYPTOGRAPH_LOCAL_SEARCH=1 to force local-only (used for tests).
    let local_only = std::env::var("CRYPTOGRAPH_LOCAL_SEARCH").unwrap_or_default() == "1";
    // Portfolio/decision questions are answered from local data; a web
    // search would return SEO noise and burn a planner call.
    let local_only_question = is_local_only_question(&question_lower);
    // Scenario runs are deterministic: skip all live research entirely (the
    // scenario JSON already carries news/intel).
    let scenario_active = crate::crypto::ai::scenario::active_scenario().is_some();

    // Agentic research: the MAIN model (CommandCode) itself decides whether
    // live data is needed and drives SEARCH / OPEN / QUOTES tools across
    // several rounds with thinking between them. Only attempted for normal
    // questions when CommandCode is configured and there is enough budget.
    let agent_attempted = !scenario_active
        && !local_only
        && !local_only_question
        && crate::crypto::ai::commandcode::is_configured()
        && remaining() >= std::time::Duration::from_secs(25);
    let mut agent_outcome = None;
    if agent_attempted {
        // Base context only: web findings arrive as tool observations in the
        // transcript, so the prompt leaves room for the tool instructions and
        // transcript.
        let agent_base_prompt = build_ask_prompt_with_budget(
            &question,
            &portfolio_context,
            &market_data,
            &market_intel_context,
            &news_context,
            &calendar_context,
            "",
            &current_date,
            reply_context.as_deref(),
            (!cc_history_str.is_empty()).then_some(cc_history_str.as_str()),
            &memory_context,
            &preferred_lang,
            ASK_CC_PROMPT_CHAR_BUDGET.saturating_sub(15_000),
        );
        if let Some(tx) = progress_tx.as_ref() {
            let _ = tx.send("\u{1f916} Agent research: deciding what to look up…".to_string());
        }
        let research = super::agent::run_agent_research(
            &client,
            &cmc,
            question,
            &agent_base_prompt,
            &ask_session_id,
            local_only,
            progress_tx.as_ref(),
            &remaining,
        )
        .await;
        // Even when the agent ran out of time before writing an answer, keep the
        // observations it already fetched so the fallback model isn't blind
        // (`web=0` used to happen after a late agent timeout).
        if !research.transcript.trim().is_empty() {
            web_search_context = format!(
                "AGENT RESEARCH NOTES (web/quote observations gathered this run; partial — agent did not finish):\n{}",
                research.transcript
            );
        }
        agent_outcome = research.outcome;
    }

    // Legacy cheap planner + summarizer flow: only when the agent did not run.
    if !scenario_active && !agent_attempted {
        let search_queries: Vec<String> = if local_only_question {
            Vec::new()
        } else {
            match plan_web_search(&client, &config.gemini_api_key, question, &detected).await {
                // A definitive NO_SEARCH is authoritative: no search and no
                // summarizer AI calls.
                PlanDecision::NoSearch => Vec::new(),
                PlanDecision::Search(planned) => {
                    // Sanity-filter planner output: weak planner models sometimes
                    // echo the user's question verbatim instead of composing an
                    // English query, or emit useless generic searches ("why did
                    // BTC fall", "crypto forecast 2026"). Echoes and low-value
                    // queries are dropped; if nothing useful remains we fall back
                    // to the event-oriented composer below.
                    let filtered: Vec<String> = planned
                        .into_iter()
                        .filter(|q| !is_echo_query(q, question) && !is_low_value_query(q))
                        .collect();
                    if !filtered.is_empty() {
                        filtered
                    } else {
                        fallback_search_queries(&question_lower, &detected)
                    }
                }
                // Planner unavailable/failed — compose a keyword query from the
                // detected symbols + topic instead of searching the raw user text.
                PlanDecision::Unavailable => fallback_search_queries(&question_lower, &detected),
            }
        };
        if !search_queries.is_empty() {
            if let Some(tx) = progress_tx.as_ref() {
                let _ = tx.send(format!(
                    "\u{1f310} Searching: {}",
                    search_queries.join(" | ")
                ));
            }
            let budget_mgr = crate::crypto::ai::search::BudgetManager::new(
                crate::crypto::ai::search::SearchBudget::new(),
            );
            // Complex questions may spawn several sub-topic queries — search them
            // all in parallel and merge (dedupe by url, cap at 8 results).
            let batches: Vec<Vec<crate::crypto::ai::search::SearchResult>> =
                futures::future::join_all(search_queries.iter().map(|q| {
                    crate::crypto::ai::search::search_dispatch(&client, &budget_mgr, q, local_only)
                }))
                .await;
            let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut merged: Vec<crate::crypto::ai::search::SearchResult> = Vec::new();
            for batch in batches {
                for r in batch {
                    if merged.len() >= 8 {
                        break;
                    }
                    if seen.insert(r.url.clone()) {
                        merged.push(r);
                    }
                }
            }
            if !merged.is_empty() {
                tracing::info!(
                    "Auto web search for ask: {} queries -> {} merged results",
                    search_queries.len(),
                    merged.len()
                );
                // Deep dive: snippets alone are too thin, so fetch the top pages
                // and have a cheap summarizer distill them into a factual digest.
                // Falls back to plain snippets if fetching/summarizing fails.
                web_search_context = fetch_and_summarize(
                    &client,
                    &config.gemini_api_key,
                    question,
                    &merged,
                    progress_tx.as_ref(),
                    local_only,
                )
                .await;
            }
        }
    }

    tracing::info!(
        "Ask prompt raw sizes: market={} intel={} news={} calendar={} web={} history_pool={} history_cc={} agent_attempted={}",
        market_data.len(),
        market_intel_context.len(),
        news_context.len(),
        calendar_context.len(),
        web_search_context.len(),
        ask_history_str.len(),
        cc_history_str.len(),
        agent_attempted
    );

    // Two prompts: a large-context one for Command Code DeepSeek Flash (keeps
    // supplementary local context, fuller news/web and longer dialogue history)
    // and the tight one for the historical pool whose Groq gate rejects >6k
    // tokens. The latter is used only if Command Code fails.
    let cc_prompt = build_ask_prompt_with_budget(
        &question,
        &portfolio_context,
        &market_data,
        &market_intel_context,
        &news_context,
        &calendar_context,
        &web_search_context,
        &current_date,
        reply_context.as_deref(),
        (!cc_history_str.is_empty()).then_some(cc_history_str.as_str()),
        &memory_context,
        &preferred_lang,
        ASK_CC_PROMPT_CHAR_BUDGET,
    );
    let pool_prompt = build_ask_prompt(
        &question,
        &portfolio_context,
        &market_data,
        &market_intel_context,
        &news_context,
        &calendar_context,
        &web_search_context,
        &current_date,
        reply_context.as_deref(),
        (!ask_history_str.is_empty()).then_some(ask_history_str.as_str()),
        &memory_context,
        &preferred_lang,
    );
    tracing::info!(
        "Ask prompt built: cc={} chars (budget {}), pool={} chars (budget {})",
        cc_prompt.len(),
        ASK_CC_PROMPT_CHAR_BUDGET,
        pool_prompt.len(),
        ASK_POOL_PROMPT_CHAR_BUDGET
    );

    let preferred_model = store.read(user_id, |p| p.settings.ai_model_override.clone());

    if let Some(tx) = progress_tx.as_ref() {
        let _ = tx.send("🧠 AI is analyzing the market data...".to_string());
    }

    let mut final_answer = if let Some(outcome) = agent_outcome {
        // The agent already searched, read pages, and checked live quotes
        // across tool rounds; its answer is the final one.
        Ok(format!(
            "{}\n\n_Gen: {} (CommandCode)_",
            outcome.answer.trim(),
            outcome.model
        ))
    } else if remaining() < std::time::Duration::from_secs(10) {
        // Context gathering alone ate the AI budget — go straight to the local
        // answer instead of starting a call that cannot finish.
        Err(anyhow::anyhow!(
            "Ask: context gathering exhausted the AI time budget"
        ))
    } else {
        let ai_budget = budget_slice(remaining(), ASK_FIRST_CALL_SECS);
        // High-priority path: Command Code DeepSeek Flash handles direct /ask.
        // When the agent ran but produced no answer (it already spent some of
        // the interval on CommandCode), still allow one bounded direct CC retry
        // if real time remains, always keeping a pool slice as a safety net.
        let mut cc_budget =
            std::cmp::min(ai_budget, std::time::Duration::from_secs(ASK_CC_FIRST_SECS));
        if agent_attempted {
            cc_budget = cc_budget.saturating_sub(std::time::Duration::from_secs(15));
        }
        let ai_started = std::time::Instant::now();

        // On any failure (no key, budget, timeout, bad answer) fall back to the
        // historical free/paid pool within the remaining time slice.
        let cc_result = if crate::crypto::ai::commandcode::is_configured()
            && cc_budget >= std::time::Duration::from_secs(15)
        {
            Some(
                match tokio::time::timeout(
                    cc_budget,
                    crate::crypto::ai::commandcode::complete_with_session(
                        crate::crypto::ai::commandcode::Purpose::Ask,
                        &cc_prompt,
                        None,
                        Some(&ask_session_id),
                    ),
                )
                .await
                {
                    Ok(res) => res,
                    Err(_) => Err(anyhow::anyhow!(
                        "CommandCode timed out after {}s",
                        cc_budget.as_secs()
                    )),
                },
            )
        } else {
            None
        };

        let pool_budget = ai_budget.saturating_sub(ai_started.elapsed());
        match cc_result {
            Some(Ok(comp)) if !comp.text.trim().is_empty() => {
                tracing::info!(
                    "Ask: CommandCode answered via {} ({} tokens, {} cached)",
                    comp.model,
                    comp.tokens,
                    comp.cached_tokens
                );
                Ok(format!(
                    "{}\n\n_Gen: {} (CommandCode)_",
                    comp.text.trim(),
                    comp.model
                ))
            }
            other => {
                if let Some(Err(e)) = &other {
                    tracing::warn!(
                        "Ask: CommandCode attempt failed ({}); falling back to pool",
                        crate::format::redact_secrets(&e.to_string())
                    );
                }
                if pool_budget < std::time::Duration::from_secs(10) {
                    Err(anyhow::anyhow!(
                        "Ask: CommandCode failed and no time left for the AI pool"
                    ))
                } else {
                    pool_answer(
                        &client,
                        &config,
                        &pool_prompt,
                        preferred_model.as_deref(),
                        sqlite.clone(),
                        pool_budget,
                    )
                    .await
                }
            }
        }
    };

    // Phase D — agentic reflection. After the first answer, a cheap reviewer
    // checks whether a specific fact is still missing (the "single-iteration"
    // complaint). If a gap is found, we run ONE extra targeted search and
    // regenerate the answer with the new facts. Bounded to one iteration, and
    // bounded by the SAME absolute deadline as the first call — it must never
    // push the request past the reserve the local answer needs.
    if !scenario_active
        && !agent_attempted
        && std::env::var("CRYPTOGRAPH_NO_REFLECT").unwrap_or_default() != "1"
        && needs_reflection(&question_lower)
        && remaining() >= std::time::Duration::from_secs(ASK_MIN_REFLECT_SECS)
    {
        if let Ok(first) = &final_answer {
            let refined = tokio::time::timeout(
                budget_slice(remaining(), ASK_REFLECT_CAP_SECS),
                reflect_and_refine(
                    &client,
                    &config.gemini_api_key,
                    question,
                    &detected,
                    &cc_prompt,
                    &pool_prompt,
                    first,
                    progress_tx.as_ref(),
                    local_only,
                    preferred_model.as_deref(),
                    sqlite.clone(),
                    true, // manual /ask: Command Code goes first
                    &ask_session_id,
                ),
            )
            .await
            .ok()
            .flatten();
            if let Some(refined) = refined {
                final_answer = Ok(refined);
            }
        }
    }

    // Guarantee an answer, at the architecture level.
    //
    // Whatever went wrong in the AI layer — full quota, every provider in a
    // ban, a stuck model, a stage that burned its budget — the user still gets
    // the real numbers from the local model. This must be unconditional: the
    // old code only fell back when the error string happened to look like a
    // quota problem, so "timed out" and "budget exhausted" surfaced as
    // "AI не дал ответа" even though everything needed for a useful answer was
    // already computed.
    let final_answer = match final_answer {
        Ok(a) => Ok(a),
        Err(e) => {
            let reason = crate::format::redact_secrets(&e.to_string());
            tracing::warn!(
                "Ask: AI layer failed ({}); answering deterministically from local data",
                reason
            );
            let quota = crate::crypto::ai::pools::quota_report();
            let local = tokio::time::timeout(
                std::time::Duration::from_secs(ASK_LOCAL_RESERVE_SECS),
                build_local_answer(
                    question,
                    &detected,
                    &portfolio_context,
                    &store,
                    user_id,
                    &cmc,
                    &sqlite,
                    quota.as_deref(),
                ),
            )
            .await;
            Ok(match local {
                Ok(text) => text,
                Err(_) => minimal_local_answer(question, &portfolio_context, &store, user_id),
            })
        }
    };

    // Persist the exchange into the active thread (bounded on disk). Replying
    // to a previous answer or just asking the next question continues the same
    // frame until the user switches threads.
    if let Ok(answer) = &final_answer {
        let _ = sqlite
            .append_thread_exchange(user_id, question, answer)
            .await;
    }

    final_answer
}

/// Historical generator+critic pool path, bounded by `budget`.
///
/// Used as the fallback whenever Command Code is unavailable, over budget,
/// timed out, or returned an empty answer.
async fn pool_answer(
    client: &reqwest::Client,
    config: &Config,
    prompt: &str,
    preferred_model: Option<&str>,
    sqlite: Arc<crate::db::SqliteStore>,
    budget: std::time::Duration,
) -> anyhow::Result<String> {
    let cap_secs = budget.as_secs();
    match tokio::time::timeout(
        budget,
        crate::crypto::ai::pipeline::call_with_critic_budget(
            client,
            &config.gemini_api_key,
            prompt,
            preferred_model,
            false, // is_json = false
            true,  // append_footer = true
            sqlite,
            budget,
        ),
    )
    .await
    {
        Ok(res) => res,
        Err(_) => Err(anyhow::anyhow!(
            "AI pipeline timed out after {}s — please try again.",
            cap_secs
        )),
    }
}

/// Deterministic answer used when every AI provider is out of free quota.
///
/// This is deliberately boring: the user's own portfolio numbers plus the
/// local forecast model. It never invents anything, so it is safe to send
/// while the quotas reset.
async fn build_local_answer(
    question: &str,
    detected: &std::collections::HashSet<String>,
    portfolio_context: &str,
    store: &Arc<Store>,
    user_id: u64,
    cmc: &Arc<CryptoClient>,
    sqlite: &Arc<crate::db::SqliteStore>,
    quota: Option<&str>,
) -> String {
    let russian = store
        .read(user_id, |p| p.settings.preferred_language.clone())
        .to_lowercase()
        .starts_with("ru");
    let mut out = String::new();
    if russian {
        out.push_str("⚠️ **AI-провайдеры не ответили — отвечаю без AI.**\n");
        if let Some(q) = quota {
            out.push_str(&format!("Лимиты: {q}.\n"));
        }
        out.push_str("Ниже — твои реальные данные и расчёт локальной модели:\n\n");
    } else {
        out.push_str("⚠️ **AI providers did not respond — answering without AI.**\n");
        if let Some(q) = quota {
            out.push_str(&format!("Limits: {q}.\n"));
        }
        out.push_str("Below: your real data and the local model output:\n\n");
    }

    out.push_str(&format!(
        "**{}:** {}\n\n",
        if russian { "Вопрос" } else { "Question" },
        question
    ));
    out.push_str(&format!(
        "**{}**\n{}\n\n",
        if russian {
            "Портфель"
        } else {
            "Portfolio"
        },
        portfolio_context
    ));

    // Symbols: what the question mentioned, then the user's core four.
    let mut syms: Vec<String> = detected.iter().cloned().collect();
    for core in ["BTC", "ETH", "SOL", "LINK"] {
        if syms.len() >= 4 {
            break;
        }
        if !syms.iter().any(|s| s.eq_ignore_ascii_case(core)) {
            syms.push(core.to_string());
        }
    }

    let mut forecast_block = String::new();
    for sym in syms.iter().take(4) {
        let built = tokio::time::timeout(
            std::time::Duration::from_secs(8),
            crate::bot::handlers::forecast::build_forecast(sym, cmc, sqlite, None),
        )
        .await;
        let Ok(Ok(f)) = built else { continue };
        let avg = store.read(user_id, |p| p.avg_buy_price(sym));
        forecast_block.push_str(&format!("**{}**\n", sym));
        for line in f.action_lines(avg, russian) {
            forecast_block.push_str(&format!("• {line}\n"));
        }
        forecast_block.push('\n');
    }
    if !forecast_block.is_empty() {
        out.push_str(&format!(
            "**{}**\n{}\n",
            if russian {
                "Прогноз (локальная модель, без AI)"
            } else {
                "Forecast (local model, no AI)"
            },
            forecast_block
        ));
    }

    out.push_str(if russian {
        "**Что делать:** подожди сброса квоты (время выше) — тогда ответы снова будут с AI. \
         Команды /forecast, /dip, /portfolio работают и сейчас, они не зависят от AI."
    } else {
        "**What to do:** wait for the quota reset (times above) — AI answers resume then. \
         /forecast, /dip and /portfolio already work without AI."
    });
    out
}

/// Last line of defence: even if building the full local answer runs out of
/// its reserve (e.g. every price feed hangs), the user still gets their
/// portfolio numbers and a concrete next step instead of an error.
fn minimal_local_answer(
    question: &str,
    portfolio_context: &str,
    store: &Arc<Store>,
    user_id: u64,
) -> String {
    let russian = store
        .read(user_id, |p| p.settings.preferred_language.clone())
        .to_lowercase()
        .starts_with("ru");
    if russian {
        format!(
            "⚠️ **AI-провайдеры не ответили, а данные не успели догрузиться.**\n\n\
             **Вопрос:** {question}\n\n\
             **Портфель:**\n{portfolio_context}\n\n\
             **Что делать:** /forecast, /dip и /portfolio считают локально и работают всегда."
        )
    } else {
        format!(
            "⚠️ **AI providers did not respond and live data did not load in time.**\n\n\
             **Question:** {question}\n\n\
             **Portfolio:**\n{portfolio_context}\n\n\
             **What to do:** /forecast, /dip and /portfolio run locally and always work."
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The whole point of the budget chain: an answer must always be produced
    /// inside the outer timeout. If this ever fails, `/ask` can again time out
    /// before the deterministic fallback runs.
    #[test]
    fn budget_chain_fits_outer_timeout() {
        let outer = super::super::ASK_OUTER_TIMEOUT_SECS;
        assert!(
            ASK_NET_BUDGET_SECS + ASK_LOCAL_RESERVE_SECS <= outer,
            "network budget {ASK_NET_BUDGET_SECS}s + local reserve {ASK_LOCAL_RESERVE_SECS}s \
             must fit inside the outer {outer}s /ask timeout"
        );
        assert!(
            ASK_FIRST_CALL_SECS <= ASK_NET_BUDGET_SECS,
            "a single generator+critic call cannot be given more than the whole net budget"
        );
        assert!(
            ASK_MIN_REFLECT_SECS < ASK_NET_BUDGET_SECS,
            "reflection must leave room for at least a minimal first call"
        );
        assert!(
            ASK_REFLECT_CAP_SECS >= ASK_MIN_REFLECT_SECS,
            "the reflection cap must not be below its own trigger threshold"
        );
    }

    /// `budget_slice` is the only place that decides how long a stage may run,
    /// so it must never hand out more than the remaining time.
    #[test]
    fn budget_slice_never_exceeds_remaining() {
        let cap = ASK_FIRST_CALL_SECS;
        let tiny = std::time::Duration::from_secs(3);
        assert_eq!(budget_slice(tiny, cap), tiny);
        let huge = std::time::Duration::from_secs(10_000);
        assert_eq!(budget_slice(huge, cap), std::time::Duration::from_secs(cap));
        let zero = std::time::Duration::ZERO;
        assert_eq!(budget_slice(zero, cap), zero);
    }
}
