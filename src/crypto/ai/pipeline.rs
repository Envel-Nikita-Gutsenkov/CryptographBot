use super::prompts::{build_moe_critic_prompt, build_news_judge_prompt};
use futures::stream::{FuturesUnordered, StreamExt};

/// Single-pass generation for short, latency-sensitive on-demand tasks.
///
/// The two-generator race plus a critic stage costs 30-60s and exists to harden
/// long-form news analysis. For a <900-char narration whose numbers are already
/// fixed by the caller it only made the "AI analysis" buttons feel dead: prod
/// logs showed `fc:ai:` taking 35s end to end while the user had already given
/// up. This path asks one cheap model and falls through the last-resort chain
/// instead, which answers in a few seconds.
pub async fn generate_quick(
    prompt: &str,
    db: std::sync::Arc<crate::db::sqlite::SqliteStore>,
) -> anyhow::Result<String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(45))
        .use_rustls_tls()
        .build()?;
    let gemini_key = std::env::var("GEMINI_API_KEY").unwrap_or_default();

    // Cheap/fast tier first: the task is narrating a table we already produced,
    // not open-ended reasoning.
    let mut last_err = anyhow::anyhow!("No quick models available");
    for alias in super::pools::get_available_models(Some("watcher")) {
        match super::providers::call_any_model(
            &client,
            &gemini_key,
            &alias,
            prompt,
            Some(db.clone()),
        )
        .await
        {
            Ok(res) => {
                let cleaned = super::providers::clean_model_output(&res);
                let trimmed = cleaned.trim();
                if !trimmed.is_empty() {
                    super::pools::record_successful_model(&alias);
                    return Ok(trimmed.to_string());
                }
                last_err = anyhow::anyhow!("model {alias} returned an empty answer");
            }
            Err(e) => {
                tracing::warn!("Quick model {alias} failed: {e}");
                last_err = e;
            }
        }
    }

    match super::providers::call_last_resort(&client, &gemini_key, prompt).await {
        Ok((label, res)) => {
            super::pools::record_successful_model(&label);
            Ok(res.trim().to_string())
        }
        Err(e) => Err(anyhow::anyhow!("{last_err}; last-resort: {e}")),
    }
}

#[allow(dead_code)]
pub async fn generate_moe_pipeline(
    prompt_base: &str,
    previous_summary: Option<&str>,
    db: std::sync::Arc<crate::db::sqlite::SqliteStore>,
) -> anyhow::Result<String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(60))
        .use_rustls_tls()
        .build()?;
    let gemini_key = std::env::var("GEMINI_API_KEY").unwrap_or_default();

    let search_budget = super::search::SearchBudget::new();
    let budget_mgr = std::sync::Arc::new(super::search::BudgetManager::new(search_budget));

    // 1. Race Dynamic Generators
    let (draft_a, draft_b, _gen_a, _gen_b) = race_dynamic_generators(
        client.clone(),
        gemini_key.clone(),
        prompt_base.to_string(),
        None,
        db.clone(),
        budget_mgr.clone(),
    )
    .await?;

    // 2. Build Critic Prompt
    let prev_context = previous_summary
        .map(|s| format!("PREVIOUS 2H SUMMARY:\n{s}\n(CRITICAL: Do not wildly contradict this unless new evidence explicitly proves otherwise.)\n"))
        .unwrap_or_default();
    let critic_prompt = build_news_judge_prompt(
        prompt_base,
        &prev_context,
        "Generator-A",
        &draft_a,
        "Generator-B",
        &draft_b,
    );

    // 3. Run Critic Queue
    let (_, res) =
        run_dynamic_critic(client, gemini_key, critic_prompt, None, db, budget_mgr).await?;
    Ok(res)
}

/// Hard prompt budget for the news summary call.
///
/// Groq's free tier refuses any prompt above ~6000 tokens
/// (`providers::call_groq_model`, 3 chars/token), and the article digest used to
/// be up to 36k chars — every Groq model answered "prompt too large" and the
/// news cycle died for BTC/GENERAL. Budget the blocks explicitly: news gets the
/// bulk, the previous summary and market context are short hints.
const NEWS_PROMPT_CHAR_BUDGET: usize = 12_000; // ≈4k tokens, leaves TPM headroom

/// Truncate the news prompt inputs so the assembled prompt fits the smallest
/// provider window. Returns `(news_text, market_data, prev_context)`.
fn budget_news_inputs(
    news_text: &str,
    market_data: &str,
    previous_summary: Option<&str>,
) -> (String, String, String) {
    let prev_context = previous_summary
        .map(|s| {
            format!(
                "PREVIOUS SUMMARY (may be stale or incorrect; reuse only claims still supported by LATEST NEWS and market status):\n{}\n(Do not contradict this wildly unless new evidence proves otherwise.)\n",
                crate::format::truncate_chars(s, 1_200)
            )
        })
        .unwrap_or_default();
    const TEMPLATE_OVERHEAD: usize = 700;
    let reserved = TEMPLATE_OVERHEAD + prev_context.chars().count() + 600;
    let news_budget = NEWS_PROMPT_CHAR_BUDGET.saturating_sub(reserved);
    (
        crate::format::truncate_chars(news_text, news_budget),
        crate::format::truncate_chars(market_data, 500),
        prev_context,
    )
}

pub async fn summarize_news_single_pass(
    symbol: &str,
    news_text: &str,
    market_data: &str,
    previous_summary: Option<&str>,
    db: std::sync::Arc<crate::db::sqlite::SqliteStore>,
) -> anyhow::Result<String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(60))
        .use_rustls_tls()
        .build()?;
    let gemini_key = std::env::var("GEMINI_API_KEY").unwrap_or_default();

    let grounding_source = news_text.to_string();
    let (news_text, market_data, prev_context) =
        budget_news_inputs(news_text, market_data, previous_summary);

    let date = chrono::Utc::now().format("%Y-%m-%d %H:%M UTC");
    let prompt = format!(
        "Current UTC date: {date}\nDo not describe past events as upcoming.\n\nYou are an expert cryptocurrency analyst acting as the Chief Editor for {symbol}.\n\n\
        Here is the current market status:\n\
        {market_data}\n\
        If the status gives a Fear & Greed Index value, quote exactly that number and classification — never invent, round or estimate the index from memory.\n\n\
        {prev_context}\n\n\
        Your task is to analyze the following latest news and summarize them into a cohesive, highly professional, and dense market summary. Focus on macro narrative, sentiment, and critical price drivers. Use bullet points. DO NOT output fluff.\n\n\
        MANDATORY GROUNDING RULES:\n\
        - Prices, percentage changes and Fear & Greed numbers may ONLY come from the current market status above. Never invent, round or recall them from memory.\n\
        - NEVER state historical superlatives such as 'lowest since <Month Year>', 'highest since', 'N-year low/high', 'three-year low', 'all-time high/low', 'record low/high' or 'multi-year' unless a LATEST NEWS article explicitly states the exact fact. Do NOT infer a multi-year record from today's price.\n\
        - Technical support/resistance levels may ONLY appear if a LATEST NEWS article explicitly gives them. Do not invent price levels.\n\
        - Every dollar amount, percentage, stolen/exploited amount and count must appear in LATEST NEWS. Attribute each figure to its own incident/source; NEVER sum or combine unrelated incidents into one aggregate claim (for example '$X stolen in Solana hacks'). If figures conflict or duplicate, report them per source without aggregating.\n\
        - Do not say hacks, exploits or outflows are 'accelerating', 'new' or 'ongoing' unless an article explicitly says so, and do not present days-old incidents as breaking news. Keep a separate 'Security incidents' section and date each item.\n\
        - The PREVIOUS SUMMARY may be stale/incorrect: do not copy unsupported claims from it, especially historical records, price levels or aggregate hack totals.\n\
        - If a detail is not clearly supported, omit it.\n\n\
        LATEST NEWS:\n\
        {news_text}\n\n\
        Provide the final summary now:"
    );

    let map_models: Vec<String> = super::pools::get_available_models(Some("news"));

    // Do not append a hardcoded model here: `gemini-2.5-flash` was always
    // appended and had exhausted its quota, so every news cycle ended with a
    // guaranteed 429. If the pool is empty the last-resort chain below is used.

    if std::env::var("CRYPTOGRAPH_DEBUG_PROMPTS").unwrap_or_default() == "1" {
        println!(
            "\n=== [AI NEWS PROMPT] ===\n{}\n=== [END PROMPT] ===\n",
            prompt
        );
    }

    let search_budget = super::search::SearchBudget::new();
    let budget_mgr = super::search::BudgetManager::new(search_budget);

    let mut last_err = anyhow::anyhow!("No models available for news mapping");
    for map_model in map_models {
        match super::providers::call_any_model_with_search(
            &client,
            &gemini_key,
            &map_model,
            &prompt,
            Some(db.clone()),
            Some(&budget_mgr),
        )
        .await
        {
            Ok(res) => {
                let cleaned = res
                    .lines()
                    .filter(|l| {
                        let tr = l.trim().to_lowercase();
                        !tr.contains("chief editor")
                            && !tr.contains("professional, dense")
                            && !tr.contains("current market status")
                            && !tr.contains("macro narrative")
                            && !tr.contains("section:")
                            && !tr.contains("section ")
                            && !tr.contains("refining the")
                            && !tr.contains("critical price drivers")
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                return Ok(sanitize_news_summary(cleaned.trim(), &grounding_source));
            }
            Err(e) => {
                tracing::warn!("Model {} failed for news: {}", map_model, e);
                if std::env::var("CRYPTOGRAPH_DEBUG_PROMPTS").unwrap_or_default() == "1" {
                    println!("   ❌ [FAILED] {}: {}", map_model, e);
                }
                last_err = e;
            }
        }
    }

    // Pool exhausted (common during a rate-limit window) — try the independent
    // provider chain instead of failing the whole news cycle.
    tracing::warn!("All news models failed; trying last-resort chain");
    match super::providers::call_last_resort(&client, &gemini_key, &prompt).await {
        Ok((_, res)) => Ok(sanitize_news_summary(res.trim(), &grounding_source)),
        Err(e) => {
            tracing::warn!("Last-resort news fallback failed: {e}");
            Err(last_err)
        }
    }
}

/// Phrase markers that assert a historical price record or multi-year extreme.
/// The news prompt forbids inventing these unless an article states them, but
/// models kept turning a current price into "lowest since Nov 2023" (2026-12-17
/// SOL alert). These are matched against model output as a deterministic guard.
const HISTORICAL_PRICE_MARKERS: &[&str] = &[
    "lowest since",
    "highest since",
    "lowest close since",
    "highest close since",
    "all-time low",
    "all-time high",
    "all time low",
    "all time high",
    "record low",
    "record high",
    "multi-year low",
    "multi-year high",
    "multi year low",
    "multi year high",
    "lowest in years",
    "highest in years",
];

fn contains_word(haystack: &str, word: &str) -> bool {
    let mut start = 0usize;
    while let Some(pos) = haystack[start..].find(word) {
        let abs = start + pos;
        let before_ok = haystack[..abs]
            .chars()
            .next_back()
            .map(|c| !c.is_alphanumeric())
            .unwrap_or(true);
        let after_ok = haystack[abs + word.len()..]
            .chars()
            .next()
            .map(|c| !c.is_alphanumeric())
            .unwrap_or(true);
        if before_ok && after_ok {
            return true;
        }
        start = abs + word.chars().next().map(|c| c.len_utf8()).unwrap_or(1);
    }
    false
}

/// Historical price-record claims present in `text` (case-insensitive).
///
/// Works without a regex dependency and intentionally errs on the side of
/// catching variants such as `3-year low`, `three year high` and `lowest since`.
pub fn historical_superlative_claims(text: &str) -> Vec<String> {
    let lower = text.to_lowercase();
    let mut found: Vec<String> = HISTORICAL_PRICE_MARKERS
        .iter()
        .filter(|m| lower.contains(**m))
        .map(|m| (*m).to_string())
        .collect();

    let low_word = contains_word(&lower, "low")
        || contains_word(&lower, "lowest")
        || contains_word(&lower, "lows");
    let high_word = contains_word(&lower, "high")
        || contains_word(&lower, "highest")
        || contains_word(&lower, "highs");
    let years: &[&str] = &[
        "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten",
        "multi", "1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "12", "15",
        "20", "30",
    ];
    for year in years {
        for sep in ["-year", " year", "-yr", " yr"] {
            let token = format!("{year}{sep}");
            if lower.contains(&token) {
                if low_word {
                    found.push(format!("{token} low"));
                }
                if high_word {
                    found.push(format!("{token} high"));
                }
            }
        }
    }

    if (contains_word(&lower, "lowest") || contains_word(&lower, "highest"))
        && lower.contains("since")
    {
        found.push(if lower.contains("lowest") {
            "lowest since".to_string()
        } else {
            "highest since".to_string()
        });
        if lower.contains("lowest") && lower.contains("highest") {
            found.push("highest since".to_string());
        }
    }

    found.sort();
    found.dedup();
    found
}

/// Normalise text into lowercase alphanumeric tokens (hyphens split), so
/// matching does not depend on punctuation or whitespace differences.
fn claim_tokens(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_string())
        .collect()
}

fn contains_contiguous(haystack: &[String], needle: &[String]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn source_supports_historical_claim(source_words: &[String], claim: &str) -> bool {
    let needle = claim_tokens(claim);
    if needle.len() == 2
        && (needle[0] == "lowest" || needle[0] == "highest")
        && needle[1] == "since"
    {
        // Allow a short gap: "lowest level since" / "lowest close since".
        for (i, w) in source_words.iter().enumerate() {
            if w != &needle[0] {
                continue;
            }
            for gap in 1..=2 {
                if source_words.get(i + gap).map(|s| s.as_str()) == Some("since") {
                    return true;
                }
            }
        }
        return false;
    }
    contains_contiguous(source_words, &needle)
}

/// True when `summary` contains a historical price-record claim not supported
/// by `source` (the article digest the summary was built from).
pub fn has_ungrounded_historical_claims(summary: &str, source: &str) -> bool {
    let source_words = claim_tokens(source);
    summary.lines().any(|line| {
        historical_superlative_claims(line)
            .iter()
            .any(|claim| !source_supports_historical_claim(&source_words, claim))
    })
}

/// Drop summary lines that assert a historical price record unsupported by the
/// source articles. When `source` is empty (reading a legacy cached summary on
/// demand) all such unverifiable claims are removed.
pub fn sanitize_news_summary(summary: &str, source: &str) -> String {
    let source_words = claim_tokens(source);
    let mut kept = Vec::new();
    let mut dropped = 0usize;
    for line in summary.lines() {
        let unsupported = historical_superlative_claims(line)
            .iter()
            .any(|claim| !source_supports_historical_claim(&source_words, claim));
        if unsupported {
            dropped += 1;
        } else {
            kept.push(line);
        }
    }
    if dropped > 0 {
        tracing::warn!(
            "news summary sanitizer dropped {dropped} unsupported historical price claim line(s)"
        );
    }
    kept.join("\n").trim().to_string()
}

pub async fn call_with_critic(
    client: &reqwest::Client,
    gemini_key: &str,
    prompt: &str,
    preferred_model: Option<&str>,
    is_json: bool,
    append_footer: bool,
    db: std::sync::Arc<crate::db::sqlite::SqliteStore>,
) -> anyhow::Result<String> {
    call_with_critic_budget(
        client,
        gemini_key,
        prompt,
        preferred_model,
        is_json,
        append_footer,
        db,
        std::time::Duration::from_secs(135),
    )
    .await
}

/// Same as [`call_with_critic`] but with an explicit total budget.
///
/// The caller may have already spent part of its own outer timeout on context
/// gathering (live prices, news, web search). Passing the *remaining* budget
/// here keeps generator + critic + last-resort inside that remaining time
/// instead of each stage claiming its own 75s/55s slice and overrunning it.
pub async fn call_with_critic_budget(
    client: &reqwest::Client,
    gemini_key: &str,
    prompt: &str,
    preferred_model: Option<&str>,
    is_json: bool,
    append_footer: bool,
    db: std::sync::Arc<crate::db::sqlite::SqliteStore>,
    budget: std::time::Duration,
) -> anyhow::Result<String> {
    if std::env::var("CRYPTOGRAPH_DEBUG_PROMPTS").unwrap_or_default() == "1" {
        println!(
            "\n=== [AI SYSTEM PROMPT] ===\n{}\n=== [END PROMPT] ===\n",
            prompt
        );
    }

    let search_budget = super::search::SearchBudget::new();
    let budget_mgr = std::sync::Arc::new(super::search::BudgetManager::new(search_budget));

    // Every stage shares ONE deadline instead of each claiming its own 120s —
    // that mismatch is what produced "Ask pipeline timed out after 180s" while
    // the last-resort fallback was never even attempted.
    let deadline = std::time::Instant::now() + budget;
    let remaining = || {
        deadline
            .saturating_duration_since(std::time::Instant::now())
            .max(std::time::Duration::from_millis(1))
    };

    // 1. Race Dynamic Generators (bounded — a stuck provider must never hang /ask)
    let (draft_a, draft_b, gen_a, gen_b) = {
        let budget = std::cmp::min(remaining(), std::time::Duration::from_secs(75));
        match tokio::time::timeout(
            budget,
            race_dynamic_generators(
                client.clone(),
                gemini_key.to_string(),
                prompt.to_string(),
                preferred_model.map(|s| s.to_string()),
                db.clone(),
                budget_mgr.clone(),
            ),
        )
        .await
        {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                // The pool did not answer in time. Falling back here (rather
                // than returning the error) keeps /ask alive: the last-resort
                // chain usually answers in under 20s.
                tracing::warn!("Generator race timed out; trying last-resort chain");
                let lr_budget = std::cmp::min(remaining(), std::time::Duration::from_secs(40));
                match tokio::time::timeout(
                    lr_budget,
                    super::providers::call_last_resort(client, gemini_key, prompt),
                )
                .await
                {
                    Ok(Ok((label, res))) => {
                        super::pools::record_successful_model(&label);
                        (
                            res.clone(),
                            String::from("(single fallback draft)"),
                            label.clone(),
                            label,
                        )
                    }
                    Ok(Err(e)) => {
                        return Err(anyhow::anyhow!(
                            "Generator race timed out and last-resort failed: {e}"
                        ))
                    }
                    Err(_) => {
                        return Err(anyhow::anyhow!("Generator stage exhausted its time budget"))
                    }
                }
            }
        }
    };

    // 2. Build Critic Prompt
    let format_instruction = if is_json {
        "You MUST output valid JSON ONLY, matching the requested format."
    } else {
        "You MUST output the final text preserving the exact HTML formatting requested."
    };
    let critic_prompt = build_moe_critic_prompt(prompt, &draft_a, &draft_b, format_instruction);

    // 3. Run Critic Queue (bounded by the shared deadline). Each critic got 25s,
    //    which reasoning-capable models (deepseek-v4-flash) consistently blew,
    //    so every /ask silently degraded to the raw generator draft. A 40s
    //    per-critic slice with a 55s stage budget still fits the 135s deadline.
    let critic_budget = std::cmp::min(remaining(), std::time::Duration::from_secs(55));
    let (critic_model, critic_res, critic_ok) = match tokio::time::timeout(
        critic_budget,
        run_dynamic_critic(
            client.clone(),
            gemini_key.to_string(),
            critic_prompt,
            preferred_model.map(|s| s.to_string()),
            db,
            budget_mgr,
        ),
    )
    .await
    {
        Ok(Ok((m, r))) => (m, r, true),
        Ok(Err(e)) => {
            tracing::warn!("Critic queue failed ({e}); using best generator draft");
            (gen_a.clone(), draft_a.clone(), false)
        }
        Err(_) => {
            tracing::warn!("Critic queue timed out; using best generator draft");
            (gen_a.clone(), draft_a.clone(), false)
        }
    };

    if is_json {
        let source = if critic_ok { &critic_res } else { &draft_a };
        let clean = super::providers::clean_model_output(source);
        let start_idx = clean.find('{').unwrap_or(0);
        let end_idx = clean.rfind('}').map(|i| i + 1).unwrap_or(clean.len());
        let clean_json = if start_idx < end_idx {
            &clean[start_idx..end_idx]
        } else {
            clean.trim()
        };
        return Ok(clean_json.to_string());
    } else {
        let clean_critic = super::providers::clean_model_output(&critic_res);
        let mut final_text = String::new();
        let mut critic_succeeded = false;

        if critic_ok {
            if let Some(start_pos) = clean_critic.find("<final_analysis>") {
                let content_start = start_pos + "<final_analysis>".len();
                if let Some(end_pos) = clean_critic[content_start..].find("</final_analysis>") {
                    let candidate = clean_critic[content_start..content_start + end_pos].trim();
                    if !candidate.is_empty() && !is_meta_critique(candidate) {
                        final_text = candidate.to_string();
                        critic_succeeded = true;
                    }
                } else {
                    let candidate = clean_critic[content_start..].trim();
                    if !candidate.is_empty() && !is_meta_critique(candidate) {
                        final_text = candidate.to_string();
                        critic_succeeded = true;
                    }
                }
            }

            if !critic_succeeded {
                let trimmed = clean_critic.trim();
                if !trimmed.is_empty() && !is_meta_critique(trimmed) {
                    final_text = trimmed.to_string();
                    critic_succeeded = true;
                }
            }
        }

        // Safe fallback if critic output was a meta-critique, empty, or malformed.
        // NEVER leak a raw chain-of-thought to the user: if every candidate is
        // meta-commentary, fail loudly instead of sending the reasoning text.
        if !critic_succeeded {
            tracing::warn!(
                "Critic output was meta-critique or malformed. Falling back to generator draft."
            );
            let clean_a = super::providers::clean_model_output(&draft_a);
            let clean_b = super::providers::clean_model_output(&draft_b);
            let usable_a = !clean_a.trim().is_empty() && !is_meta_critique(&clean_a);
            let usable_b = !clean_b.trim().is_empty() && !is_meta_critique(&clean_b);
            if usable_a {
                final_text = clean_a.trim().to_string();
            } else if usable_b {
                final_text = clean_b.trim().to_string();
            } else {
                return Err(anyhow::anyhow!(
                    "All model outputs were meta-commentary or empty — refusing to send raw reasoning. Please try again."
                ));
            }
        }

        if append_footer {
            let fmt = |alias: &str| -> String {
                let provs = super::pools::providers_for_alias(alias);
                if provs.is_empty() {
                    alias.to_string()
                } else {
                    format!("{} ({})", alias, provs.join("/"))
                }
            };
            let gen_label = if gen_a == gen_b {
                fmt(&gen_a)
            } else {
                format!("{} + {}", fmt(&gen_a), fmt(&gen_b))
            };
            let critic_label = if critic_succeeded {
                format!(" → Critic: {}", fmt(&critic_model))
            } else {
                String::new()
            };
            return Ok(format!("{final_text}\n\n_Gen: {gen_label}{critic_label}_"));
        } else {
            return Ok(final_text);
        }
    }
}

pub fn is_meta_critique(text: &str) -> bool {
    let lower = text.to_lowercase();
    let meta_indicators = [
        "draft a",
        "draft b",
        "draft 1",
        "draft 2",
        "looking at draft",
        "evaluating both drafts",
        "evaluating the drafts",
        "comparing drafts",
        "checking for hallucinations",
        "check for hallucinations",
        "in terms of hallucinations",
        "the user wants me to evaluate",
        "the user is asking me to evaluate",
        "okay, let's tackle this",
        "let me start by",
        "i'll start by",
        "i will start by",
        "first, let me",
        "let me analyze",
        "let me think",
        "let me consider",
        "let me check",
        "let me review",
        "let me look at",
        "let me break down",
        "let's break this down",
        "i need to analyze",
        "i need to check",
        "i need to verify",
        "i need to evaluate",
        "let's analyze the request",
        "хорошо, я должен проанализировать",
        "я должен проанализировать",
        "я должен проверить",
        "я должен оценить",
        "мне нужно проанализировать",
        "мне нужно проверить",
        "мне нужно оценить",
        "начну с проверки",
        "я должен оценить два черновика",
        "черновик а",
        "черновик б",
        "черновика а",
        "черновика б",
        "оцениваю черновики",
        "проверка черновиков",
    ];

    for ind in &meta_indicators {
        if lower.contains(ind) {
            return true;
        }
    }

    false
}

pub async fn race_dynamic_generators(
    client: reqwest::Client,
    gemini_key: String,
    prompt: String,
    preferred_model: Option<String>,
    db: std::sync::Arc<crate::db::sqlite::SqliteStore>,
    budget: std::sync::Arc<super::search::BudgetManager>,
) -> anyhow::Result<(String, String, String, String)> {
    // Race three generators, not two: providers that are banned or rate-limited
    // fail in milliseconds, and with only two slots the second lane sat idle
    // while a replacement model was being spun up — that is how a live pool of
    // 17 candidates produced zero drafts.
    const RACE_WIDTH: usize = 3;
    const CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

    let mut gens = super::pools::get_available_models(Some("main"));

    if let Some(pref) = preferred_model {
        if let Some(idx) = gens.iter().position(|m| m == pref.as_str()) {
            let p = gens.remove(idx);
            gens.insert(0, p);
        }
    }

    let mut tasks = FuturesUnordered::new();
    let mut successful: Vec<(String, String)> = Vec::new();

    for _ in 0..RACE_WIDTH {
        if !gens.is_empty() {
            let model = gens.remove(0);
            let c = client.clone();
            let k = gemini_key.clone();
            let p = prompt.clone();
            let db2 = db.clone();
            let budget2 = budget.clone();
            tasks.push(tokio::spawn(async move {
                let model_clone = model.clone();
                let res = tokio::time::timeout(
                    CALL_TIMEOUT,
                    super::providers::call_any_model_with_search(
                        &c,
                        &k,
                        &model,
                        &p,
                        Some(db2),
                        Some(&budget2),
                    ),
                )
                .await
                .unwrap_or_else(|_| {
                    Err(anyhow::anyhow!(
                        "Generator {} timed out after {}s",
                        model_clone,
                        CALL_TIMEOUT.as_secs()
                    ))
                });
                (model_clone, res)
            }));
        }
    }

    while let Some(res) = tasks.next().await {
        match res {
            Ok((model, Ok(draft))) => {
                tracing::info!("Generator {} finished successfully!", model);
                if std::env::var("CRYPTOGRAPH_DEBUG_PROMPTS").unwrap_or_default() == "1" {
                    println!("\n=== GENERATOR {model} DRAFT ===\n{draft}\n=== END DRAFT ===");
                }
                super::pools::record_successful_model(&model);
                successful.push((model, draft));
                if successful.len() >= 2 {
                    // Cancel still-running calls: dropping a Tokio JoinHandle
                    // only detaches it, so the losing generator would keep
                    // burning provider quota after the answer is already chosen.
                    for task in tasks.iter() {
                        task.abort();
                    }
                    let (m0, d0) = successful.remove(0);
                    let (m1, d1) = successful.remove(0);
                    return Ok((d0, d1, m0, m1));
                }
            }
            Ok((model, Err(e))) => {
                tracing::warn!("Generator {} failed: {}", model, e);
                if std::env::var("CRYPTOGRAPH_DEBUG_PROMPTS").unwrap_or_default() == "1" {
                    println!("   ❌ [FAILED] Generator {}: {}", model, e);
                }
                if !gens.is_empty() {
                    let next_model = gens.remove(0);
                    let c = client.clone();
                    let k = gemini_key.clone();
                    let p = prompt.clone();
                    let db3 = db.clone();
                    let budget3 = budget.clone();
                    tasks.push(tokio::spawn(async move {
                        let next_model_clone = next_model.clone();
                        let res = tokio::time::timeout(
                            CALL_TIMEOUT,
                            super::providers::call_any_model_with_search(
                                &c,
                                &k,
                                &next_model,
                                &p,
                                Some(db3),
                                Some(&budget3),
                            ),
                        )
                        .await
                        .unwrap_or_else(|_| {
                            Err(anyhow::anyhow!(
                                "Generator {} timed out after {}s",
                                next_model_clone,
                                CALL_TIMEOUT.as_secs()
                            ))
                        });
                        (next_model_clone, res)
                    }));
                }
            }
            Err(e) => {
                tracing::warn!("Task panic: {}", e);
            }
        }
    }

    if successful.len() == 1 {
        tracing::warn!("Only got 1 successful draft out of all generators.");
        let (m0, d0) = successful.remove(0);
        return Ok((
            d0,
            String::from("No second draft available (all other models failed)."),
            m0.clone(),
            m0,
        ));
    }

    // Last resort: try several independent providers so a single outage (e.g.
    // Gemini quota) can't hard-fail the pipeline when the pool is exhausted.
    tracing::warn!("All generators failed. Trying last-resort fallback...");
    match super::providers::call_last_resort(&client, &gemini_key, &prompt).await {
        Ok((label, res)) => {
            super::pools::record_successful_model(&label);
            return Ok((
                res.clone(),
                String::from("(single fallback draft)"),
                label.clone(),
                label,
            ));
        }
        Err(e) => tracing::warn!("Last-resort fallback failed: {}", e),
    }

    Err(anyhow::anyhow!("Failed to generate any successful drafts"))
}

pub async fn run_dynamic_critic(
    client: reqwest::Client,
    gemini_key: String,
    critic_prompt: String,
    preferred_model: Option<String>,
    db: std::sync::Arc<crate::db::sqlite::SqliteStore>,
    budget: std::sync::Arc<super::search::BudgetManager>,
) -> anyhow::Result<(String, String)> {
    let mut critics = super::pools::get_available_models(Some("critic"));

    if let Some(pref) = preferred_model {
        if let Some(idx) = critics.iter().position(|m| m == pref.as_str()) {
            let p = critics.remove(idx);
            critics.insert(0, p);
        }
    }

    let mut last_err = anyhow::anyhow!("No critics available");
    for critic in critics {
        tracing::info!("Trying critic: {}", critic);
        if std::env::var("CRYPTOGRAPH_DEBUG_PROMPTS").unwrap_or_default() == "1" {
            println!(">> [AI Model Call] Critic {}", critic);
        }
        match tokio::time::timeout(
            super::providers::CRITIC_CALL_TIMEOUT,
            super::providers::call_any_model_with_search(
                &client,
                &gemini_key,
                &critic,
                &critic_prompt,
                Some(db.clone()),
                Some(&budget),
            ),
        )
        .await
        {
            Ok(Ok(res)) => {
                tracing::info!("Critic {} finished successfully!", critic);
                if std::env::var("CRYPTOGRAPH_DEBUG_PROMPTS").unwrap_or_default() == "1" {
                    println!("\n=== CRITIC {critic} OUTPUT ===\n{res}\n=== END CRITIC ===");
                }
                super::pools::record_successful_model(&critic);
                return Ok((critic, res));
            }
            Ok(Err(e)) => {
                tracing::warn!("Critic {} failed: {}", critic, e);
                if std::env::var("CRYPTOGRAPH_DEBUG_PROMPTS").unwrap_or_default() == "1" {
                    println!("   ❌ [FAILED] Critic {}: {}", critic, e);
                }
                last_err = e;
                continue;
            }
            Err(_) => {
                tracing::warn!(
                    "Critic {} timed out after {}s",
                    critic,
                    super::providers::CRITIC_CALL_TIMEOUT.as_secs()
                );
                last_err = anyhow::anyhow!(
                    "Critic {} timed out after {}s",
                    critic,
                    super::providers::CRITIC_CALL_TIMEOUT.as_secs()
                );
                continue;
            }
        }
    }

    // Last resort: try several independent providers so a single outage (e.g.
    // Gemini quota) can't hard-fail the critic stage when the pool is exhausted.
    tracing::warn!("All critics failed. Trying last-resort fallback...");
    match super::providers::call_last_resort(&client, &gemini_key, &critic_prompt).await {
        Ok((label, res)) => {
            super::pools::record_successful_model(&label);
            return Ok((label, res));
        }
        Err(e) => tracing::warn!("Last-resort critic fallback failed: {}", e),
    }

    Err(last_err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::ai::providers::clean_model_output;

    #[test]
    fn news_prompt_budget_fits_groq_window() {
        // The regression: a 36k-char digest assembled a ~13k-token prompt, so
        // every Groq model refused it and the whole news cycle failed.
        let articles = "x".repeat(36_000);
        let prev = "y".repeat(8_000);
        let (news, market, prev_ctx) =
            budget_news_inputs(&articles, "m".repeat(2_000).as_str(), Some(&prev));
        let total = news.chars().count() + market.chars().count() + prev_ctx.chars().count();
        assert!(
            total <= NEWS_PROMPT_CHAR_BUDGET,
            "budgeted blocks are {total} chars, budget {NEWS_PROMPT_CHAR_BUDGET}"
        );
        // ~5.2k tokens
        assert!(total / 3 < 6_000);
        assert!(
            news.len() > 5_000,
            "news digest must keep most of the budget"
        );
    }

    #[test]
    fn sanitizer_drops_fabricated_sol_historical_record() {
        let source = "1. Solana network activity rose. SOL trades near 55 USD after a 7-day drop.\n";
        let summary = "- SOL is at $55.50 (lowest since Nov 2023) with $50 support cracking.\n- 24h volume increased.\n- SOL just hit a 3-year low.";
        assert!(has_ungrounded_historical_claims(summary, source));
        let clean = sanitize_news_summary(summary, source);
        assert!(!clean.contains("lowest since"), "{clean}");
        assert!(!clean.contains("3-year low"), "{clean}");
        assert!(clean.contains("24h volume increased."), "{clean}");
    }

    #[test]
    fn sanitizer_keeps_historical_claim_when_article_states_it() {
        let source = "1. Analysts note SOL closed at its lowest since Nov 2023.";
        let summary = "- SOL is at its lowest since Nov 2023.";
        assert!(!has_ungrounded_historical_claims(summary, source));
        assert_eq!(sanitize_news_summary(summary, source), summary);

        // "lowest close since" also supports the shorter "lowest since" claim.
        let source2 = "SOL fell to its lowest close since Nov 2023.";
        assert!(!has_ungrounded_historical_claims(summary, source2));
    }

    #[test]
    fn sanitizer_ignores_unrelated_lowest_and_since_words() {
        // Separate occurrences somewhere in the feed must not ground a
        // historical record claim (regression for the broad phrase check).
        let source = "The exchange fee is the lowest among peers. Volume rose since yesterday.";
        let summary = "- SOL is at $55.50 (lowest since Nov 2023).";
        assert!(has_ungrounded_historical_claims(summary, source));
        let clean = sanitize_news_summary(summary, source);
        assert!(!clean.contains("lowest since"), "{clean}");
    }

    #[test]
    fn historical_claim_detector_catches_variants_but_not_normal_moves() {
        assert!(historical_superlative_claims("SOL just hit a 3-year low").iter().any(|h| h.contains("3-year")));
        assert!(historical_superlative_claims("lowest since Nov 2023").contains(&"lowest since".to_string()));
        assert!(historical_superlative_claims("BTC set an all-time high").contains(&"all-time high".to_string()));
        assert!(historical_superlative_claims("three year high for ETH").iter().any(|h| h.contains("three year")));
        assert!(historical_superlative_claims("SOL dropped 9% over 7 days to $55.50").is_empty());
        assert!(historical_superlative_claims("BTC is up 5% in 24h; support at 70000").is_empty());
    }

    #[test]
    fn test_is_meta_critique_detection() {
        assert!(is_meta_critique("Okay, let's tackle this. The user wants me to evaluate two drafts based on the original request... Looking at Draft A: ... Draft B: ... Now, checking for hallucinations."));
        assert!(is_meta_critique("Хорошо, я должен проанализировать вопрос пользователя о том, когда криптовалюты вернутся..."));
        assert!(is_meta_critique(
            "In evaluating both drafts, Draft A has better numbers."
        ));
        assert!(!is_meta_critique("Bitcoin is currently trading at 64,000 USD. Technical indicators suggest strong support at 62,000 USD."));
    }

    #[test]
    fn test_is_meta_critique_catches_leaked_cot() {
        // Exact patterns observed leaking to the user on 2026-08-29 (Cohere
        // reasoning models emitting their chain-of-thought as the answer).
        assert!(is_meta_critique(
            "Okay, let me start by carefully reviewing the user's question and the provided data. The user is asking when they can expect their crypto holdings to return to their average purchase prices."
        ));
        assert!(is_meta_critique(
            "Хорошо, я должен проанализировать вопрос пользователя о том, когда криптовалюты вернутся к его средним ценам покупки и произойдет ли это в этом году. Начну с проверки предоставленных данных."
        ));
        assert!(is_meta_critique(
            "I'll start by reviewing the portfolio data and checking the current market conditions."
        ));
        assert!(is_meta_critique(
            "Let me analyze the user's question about when BTC might return to 60-63k."
        ));
        assert!(is_meta_critique(
            "Мне нужно проверить текущие цены и сравнить их со средними закупочными."
        ));
    }

    #[test]
    fn test_is_meta_critique_does_not_flag_real_answers() {
        // Real answers from the chat log must NOT be flagged.
        assert!(!is_meta_critique(
            "Здорово, братан! Вопрос отличный и очень своевременный. Давай снимем розовые очки, посмотрим на сухие цифры рынка на сегодня и разберем, реально ли увидеть твои средние закупочные цены до конца этого года."
        ));
        assert!(!is_meta_critique(
            "Понимаю ваше беспокойство — цены действительно выросли. Давайте разберёмся, почему был дан тот сигнал и как действовать дальше."
        ));
        assert!(!is_meta_critique(
            "BTC is trading at 78,000 USD, up 23% over 7 days. Support sits at 70,000 USD."
        ));
    }

    #[test]
    fn test_clean_model_output_stripping() {
        let think_sample = "<think>Let me evaluate this carefully...\nDraft A is okay.</think>Ethereum dropped 5% over 7 days.";
        assert_eq!(
            clean_model_output(think_sample),
            "Ethereum dropped 5% over 7 days."
        );

        let unclosed_think = "<think>Still thinking and cut off...";
        assert_eq!(clean_model_output(unclosed_think), "");

        let clean_text = "Standard response without tags.";
        assert_eq!(
            clean_model_output(clean_text),
            "Standard response without tags."
        );
    }
}
