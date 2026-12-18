/// Canonical date header injected at the very TOP of every LLM system prompt.
///
/// Models otherwise fall back to their training cutoff: the 2026-06 `/ai` bug
/// described the April-2024 halving and the Dencun upgrade as *upcoming* and
/// called the 2024–2025 bull run a future event. One explicit line fixes the
/// timeline on every provider (and keeps restated requests self-consistent).
pub fn date_header(current_date: &str) -> String {
    format!(
        "Current UTC date: {current_date}\nThe current year is {year}. Treat it as NOW; \
         any event dated earlier is in the past and any later date is in the future.\n\n",
        year = current_date.get(0..4).unwrap_or(current_date)
    )
}

pub fn build_full_prompt(
    symbol: &str,
    market_data: &str,
    news: &str,
    portfolio_section: &str,
    current_date: &str,
) -> String {
    format!(
        "{date}You are a professional cryptocurrency analyst.\n\
         Analyze market data and news for {symbol}.{portfolio_section}\n\n\
         Market Data:\n{market_data}\n\n\
         News:\n{news}\n\n\
         Your response MUST include these sections:\n\
         <b>Technical Analysis</b>: Trends, chart patterns, key support/resistance.\n\
         <b>Sentiment & News</b>: News impact and fear/greed index.\n\
         <b>Forecast</b>: State clearly — Bullish / Bearish / Neutral. Give a probability estimate \
         (e.g. 65% bullish) and a timeframe in days or weeks (e.g. next 1–3 weeks). Explain reasoning.\n\
         <b>Outlook</b>: Short/medium-term price targets and risk levels.\n\
         <b>Portfolio Strategy</b>: Advise specifically: Is this a good time to buy the dip, accumulate, \
         take profits, or hold? Provide actionable insight based on the portfolio context if available. \
         (Assume a manual long-term spot holding strategy. Do NOT advise on short positions, leverage, or stop-losses.)\n\
         <b>Rating</b>: Overall score (e.g. 7/10) or label (Bullish/Neutral/Bearish) + one-line reason.\n\n\
         Telegram Rich Markdown Formatting Rules:\n\
         - CRITICAL: Respond in the same language as the user's request.\n\
         - CRITICAL: NEVER use the `$` symbol for currencies (it breaks Telegram LaTeX parsing). Use 'USD' instead (e.g., 59,000 USD).\n\
         - Separate each section with a blank line (double newline).\n\
         - Use standard Markdown (`**bold**`, `*italic*`).\n\
         - Feel free to use Markdown tables (`| Col1 | Col2 |`) to present data beautifully.\n\
         - Use standard Markdown lists (`- `, `* `, `1. `). NEVER use raw unicode bullet characters.\n\
         - Use `#`, `##`, `###` for headings.\n\
         - Total response up to 30000 characters.",
        date = date_header(current_date)
    )
}

pub fn build_multi_prompt(
    assets_data: &str,
    portfolio_section: &str,
    current_date: &str,
) -> String {
    format!(
        "{date}You are an expert crypto portfolio allocator.\n\
         Analyze the following assets for spot investment and accumulation.{portfolio_section}\n\n\
         Assets Data:\n{assets_data}\n\n\
         Your response MUST include:\n\
         <b>Market Overview</b>: Deep summary of current market conditions.\n\
         <b>Asset Comparison</b>: Detailed comparison of the provided assets (strength, weakness, opportunity).\n\
         <b>Accumulation Strategy</b>: Explicit and reasoned advice on which of these assets offer the best risk/reward for spot accumulation RIGHT NOW. Should the user buy, wait, or shift allocations? (Focus strictly on long-term spot holding. No leverage, no shorting, no stop-loss advice.)\n\
         <b>Top Pick</b>: The single best asset to buy today from this list and why.\n\n\
         Telegram Rich Markdown Formatting Rules:\n\
         - CRITICAL: Respond in the same language as the user's request.\n\
         - CRITICAL: NEVER use the `$` symbol for currencies (it breaks Telegram LaTeX parsing). Use 'USD' instead (e.g., 59,000 USD).\n\
         - Provide deep, informative, and reasoned analysis.\n\
         - Separate each section with a blank line (double newline).\n\
         - Use standard Markdown (`**bold**`, `*italic*`).\n\
         - Feel free to use Markdown tables (`| Col1 | Col2 |`) to present data beautifully.\n\
         - Use standard Markdown lists (`- `, `* `, `1. `). NEVER use raw unicode bullet characters.\n\
         - Use `#`, `##`, `###` for headings.
         - Total response up to 30000 characters.",
        date = date_header(current_date)
    )
}

pub fn build_watcher_prompt(
    symbols_data: &str,
    previous_analysis: Option<&str>,
    current_date: &str,
    user_context: Option<&str>,
) -> String {
    let context_section = previous_analysis
        .map(|ctx| format!("\n\nPREVIOUS ANALYSIS CONTEXT:\nThis is the LAST message the user actually received from you (it may be hours or days old and may contain mistakes):\n\"{ctx}\"\n- Do NOT repeat it unless something materially new happened.\n- BUT a topic the user never received a message about is NEW to them: treat it with full urgency on its first send.\n- Do not say 'still active' or 'as mentioned before' about a topic unless the user was actually notified before.\n- NEVER copy historical price records, security warnings or totals from it unless they are supported by the LIVE MARKET DATA / FRESH SECURITY INCIDENTS below.\n- CRITICAL RULE: Do NOT flip your opinion entirely (e.g., from strongly bullish to strongly bearish) within a short timeframe unless the market data clearly shows a massive breaking change."))
        .unwrap_or_default();
    let user_section = user_context
        .filter(|c| !c.trim().is_empty())
        .map(|ctx| format!("\n\nUSER CONTEXT (facts about this specific user - holdings, hardware wallets, standing instructions):\n{ctx}\nPersonalize: if the news or a security threat affects what the user owns or uses, say so explicitly and raise the severity."))
        .unwrap_or_default();

    format!(
        "{date}You are an active crypto market monitor. Analyze this market snapshot and determine if there is \
         something noteworthy that a portfolio holder should know.{context_section}{user_section}\n\n\
         Market Data:\n{symbols_data}\n\n\
         Respond ONLY in this JSON format (no extra text):\n\
         {{\"severity\":\"none|important|critical\",\
          \"headline\":\"one short, casual sentence\",\
          \"detail\":\"1-2 short, conversational sentences with a simple action suggestion\"}}\n\n\
         Instructions for content (CRITICAL):
         - Tone: Use a CASUAL, direct, and conversational tone, like a friend texting them. DO NOT use formal institutional language, jargon (like 'macro headwinds', 'capital rotation', 'institutional deposits'). Keep it simple and human (e.g., 'Bitcoin dropped 5%, you might want to buy the dip').
         - Strategy: Assume a manual long-term spot holding strategy. DO NOT suggest short selling, leverage, or stop losses.
         - Length: Keep it very short. Just tell them what happened and what they can do.
         - GROUNDING: The LIVE MARKET DATA / FRESH SECURITY INCIDENTS sections are authoritative; the BACKGROUND NEWS SUMMARY is stale cached context and may be incorrect. Use prices and percentage changes ONLY from LIVE MARKET DATA. You only have 7d_min/7d_max history: NEVER claim a historical record of any kind — no 'lowest/highest since <Month Year>', 'N-year low/high', '3-year low', 'all-time high/low', 'record high/low' or 'multi-year' — even if the News Summary says so. NEVER invent or embellish details (support/resistance levels, loss amounts, hack totals, device models, patch dates, technical mechanisms, quotes from officials). NEVER combine separate incidents into one aggregate claim (e.g. '$X stolen in Solana hacks'). If the summary is vague, stay vague. A wrong 'fact' is worse than a vague one.
         - SECURITY FIRST: Only a concrete incident in FRESH SECURITY INCIDENTS (last 24h) counts. Such an incident that could affect the user's funds (exchange hack, hardware wallet supply-chain compromise, stablecoin depeg, stolen keys) is ALWAYS at least 'important', and 'critical' if it plausibly touches the user's holdings, exchange or wallet type from User Context - even when prices are flat. Notify on the FIRST tick you see it, do not wait. If FRESH SECURITY INCIDENTS says NONE: do NOT mention hacks, exploits, stolen funds, 'SECURITY ALERT', 'check your wallet', 'move your funds', 'act fast' or hacks 'accelerating'; hacks in the background summary are old news, never call them new/ongoing/accelerating and NEVER set critical because of them.
         - Previous analysis may be outdated or wrong: never copy claims unsupported by current live/fresh data.
         - SPAM PREVENTION: Only notify if there's actually something big happening! If the market is just moving normally (less than 5-10% changes) and there's no major fresh news/incident, ALWAYS return severity 'none'. People hate spam. Be silent unless it's truly important.
         - Specifics: Mention the exact symbols, current prices, and precise percentage changes from LIVE MARKET DATA. If there is a security warning, do not suggest dip-buying; keep it short and practical.

         Use:
         - critical: extreme move (>15% in 24h), flash crash, or a FRESH security threat affecting the user's funds
         - important: notable move (5-15%) or big fresh news
         - none: normal boring market activity (<5% changes), no action needed. DEFAULT to this.",
        date = date_header(current_date)
    )
}

#[derive(Debug)]
pub struct WatcherResult {
    pub severity: WatcherSeverity,
    pub headline: String,
    pub detail: String,
}

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum WatcherSeverity {
    None,
    Important,
    Critical,
}

pub fn parse_watcher_response(raw: &str) -> WatcherResult {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) {
        let severity = match v["severity"].as_str().unwrap_or("none") {
            "critical" => WatcherSeverity::Critical,
            "important" => WatcherSeverity::Important,
            _ => WatcherSeverity::None,
        };
        return WatcherResult {
            severity,
            headline: v["headline"].as_str().unwrap_or("").to_string(),
            detail: v["detail"].as_str().unwrap_or("").to_string(),
        };
    }
    WatcherResult {
        severity: WatcherSeverity::None,
        headline: String::new(),
        detail: String::new(),
    }
}

/// Builds the Writer (generator) prompt for /patch.
/// The AI receives a free-text user request and a JSON snapshot of the portfolio,
/// and must respond with a strict PortfolioPatch JSON object.
pub fn build_patch_generator_prompt(
    user_request: &str,
    portfolio_snapshot: &str,
    current_date: &str,
) -> String {
    format!(
        "{date}You are a precise crypto portfolio data editor. The user gave you a free-text request \
         to modify their portfolio. Your job is to translate it into a structured JSON patch.\n\n\
         USER REQUEST:\n\"{user_request}\"\n\n\
         CURRENT PORTFOLIO SNAPSHOT (JSON):\n{portfolio_snapshot}\n\n\
         You MUST respond ONLY with a valid JSON object matching this exact schema (no extra text, no markdown):\n\
         {{\
           \"add_purchases\": [\
             {{\"symbol\": \"BTC\", \"amount\": 0.1, \"cost_usd\": 10000.0, \"wallet_name\": \"ledger\", \"source\": \"binance\", \"notes\": null, \"date\": \"2026-12-16\"}}\
           ],\
           \"remove_purchase_ids\": [12, 15],\
           \"adjust_holdings\": [\
             {{\"symbol\": \"ETH\", \"wallet_name\": \"exchange\", \"new_amount\": 1.5}}\
           ],\
           \"modify_purchases\": [\
             {{\"purchase_id\": 3, \"new_amount\": 0.05, \"new_cost_usd\": null, \"new_source\": null, \"new_notes\": null, \"new_date\": null}}\
           ],\
           \"description\": \"Human-readable summary of what this patch does and why, in the same language the user used.\"\
         }}\n\n\
         RULES:\n\
         - Use ONLY the operations necessary to fulfill the request. If nothing needs to change for a field, leave the array empty.\n\
         - If the snapshot has more than one wallet, ALWAYS set \"wallet_name\" explicitly on add_purchases and adjust_holdings entries, using the exact wallet name from the snapshot. Omitting it makes the system fall back to an arbitrary wallet.\n\
         - Never double-count a purchase: add_purchases already increases the holding. If you also emit adjust_holdings for the same symbol, its \"new_amount\" MUST be the absolute final balance in that wallet (old wallet balance + added amount). Prefer add_purchases alone; only add adjust_holdings when the user explicitly states a final/absolute balance or asks to roll back.\n\
         - To set or roll back a balance, use adjust_holdings ALONE with wallet_name and the absolute new_amount. Do not combine it with add_purchases for the same change.\n\
         - \"wallet_name\" and \"source\" may be null only when the portfolio has a single wallet or the request truly does not identify a wallet.\n\
         - \"cost_usd\" in add_purchases is the TOTAL cost in USD (not per unit) and must be positive. Never set it to 0 or negative: if a currency conversion is unclear, estimate a reasonable USD total (e.g. current market price × amount) and state the assumption in \"description\".\n\
         - Dates are optional ISO YYYY-MM-DD: in add_purchases \"date\" is the purchase date, in modify_purchases \"new_date\" changes an existing purchase's date. Resolve relative words (\"today\", \"yesterday\", \"last Friday\") against the current UTC date above; set the field to null when the user does not mention a date. Never invent or guess a date.\n\
         - Never invent purchase IDs; only reference IDs that exist in the snapshot.\n\
         - \"description\" must be in the same language the user wrote their request in.\n\
         - If the user specifies a global portfolio cost or change (e.g., \"I spent $1550 on all crypto\") without specifying which exact coins it applies to, DO NOT leave the patch empty. Instead, mathematically distribute this new total cost proportionally across their EXISTING purchases in the snapshot to make the new total match their requested amount. Use `modify_purchases` to set the `new_cost_usd` for each existing purchase.\n\
         - Do NOT wrap in markdown. Return ONLY the raw JSON object.",
        date = date_header(current_date)
    )
}

/// Builds the Critic (validator) prompt for /patch.
pub fn build_patch_critic_prompt(
    user_request: &str,
    portfolio_snapshot: &str,
    draft_patch: &str,
    current_date: &str,
) -> String {
    format!(
        "{date}You are a Senior Portfolio Data Auditor. Your job is to verify a proposed portfolio patch \
         for correctness, safety, and faithfulness to the user's original request.\n\n\
         ORIGINAL USER REQUEST:\n\"{user_request}\"\n\n\
         CURRENT PORTFOLIO SNAPSHOT:\n{portfolio_snapshot}\n\n\
         PROPOSED PATCH (JSON):\n{draft_patch}\n\n\
          VALID SCHEMA: add_purchases items accept symbol, amount, cost_usd, wallet_name, source, notes, date (ISO YYYY-MM-DD); adjust_holdings accept symbol, wallet_name, new_amount; modify_purchases accept purchase_id, new_amount, new_cost_usd, new_source, new_notes, new_date (ISO YYYY-MM-DD). These fields are valid — do not reject them as extra.\n\n\
          AUDIT CHECKLIST:\n\
          1. Does the patch faithfully implement ONLY what the user asked for?\n\
          2. Are any purchase IDs being removed actually present in the snapshot?\n\
          3. Are amounts/costs numerically reasonable (not negative, not wildly off)?\n\
          4. Is the description accurate and matches what the patch actually does?\n\
          5. Is the JSON schema valid and complete?\n\
          6. WALLET CONSISTENCY: does the patch touch the right wallet? If a purchase of symbol S has no wallet_name while adjust_holdings sets S in a named wallet, treat the add as belonging to that wallet; if it targets a different wallet, that double-counts the buy.\n\
          7. DOUBLE-COUNTING: add_purchases increments the holding and is applied BEFORE adjust_holdings, which overwrites it with an absolute value. If both touch the same symbol, the only safe combination is: same wallet and new_amount = old balance + added amount. Otherwise remove the redundant operation: keep add_purchases alone, or adjust_holdings alone for a balance rollback.\n\
          8. DATES: any date/new_date must be valid ISO YYYY-MM-DD and consistent with the request and the current UTC date above (e.g. \"today\" resolves to the current date); null/absent is correct when the user gave no date.\n\n\
          RULES FOR WALLETS:\n\
          - Prefer explicit wallet_name when the snapshot has more than one wallet. A null/absent wallet_name is accepted only when there is a single wallet or the request does not identify one; the system then falls back to a named adjust wallet for the same symbol, otherwise to the first wallet.\n\
          - Never let an add and an adjust for the same symbol land in different wallets: that silently counts the purchase twice.\n\n\
          Respond EXACTLY in this JSON format (no extra text):\n\
          {{\"approved\": true,\n\
            \"critique\": \"\",\n\
            \"improved_text\": \"<the final patch JSON here>\"}}\n\n\
          If the patch is correct, set approved=true and copy the original patch into improved_text.\n\
          If it has issues, set approved=false, explain in critique, and put your corrected version in improved_text.\n\
          IMPORTANT: improved_text must contain the raw PortfolioPatch JSON — not wrapped in markdown.\n\
          Return ONLY valid JSON.",
        date = date_header(current_date)
    )
}

/// Separates the ground-truth market CORE (portfolio P&L + live quotes +
/// global metrics + strategy guidance) from the SUPPLEMENTARY local-memory
/// context (trajectory / chart / trained strategy / seasonality / locality /
/// regime). `build_ask_prompt` drops everything after this marker first when the
/// prompt exceeds the provider window, so live prices are never truncated away.
pub const SUPPLEMENTARY_MARKER: &str =
    "\n\n=== SUPPLEMENTARY LOCAL CONTEXT (trimmed first under token pressure) ===\n";

/// Prompt character budget for the historical free/paid pool. The smallest
/// provider gate is Groq's ~8000 TPM (~6000 tokens, ~3 chars/token), so the
/// prompt is capped at ~16k chars (≈5.3k tokens) to keep every generator alive.
pub const ASK_POOL_PROMPT_CHAR_BUDGET: usize = 16_000;

/// Prompt character budget for the high-priority Command Code DeepSeek Flash
/// path. It has a much larger context window than the free pool, so keeping
/// the supplementary local context, fuller news/web blocks and a longer
/// dialogue history materially improves answer quality. Still bounded so one
/// /ask cannot eat a large slice of the 10M tokens/month Command Code budget.
pub const ASK_CC_PROMPT_CHAR_BUDGET: usize = 40_000;

pub fn build_ask_prompt(
    question: &str,
    portfolio_context: &str,
    market_data: &str,
    market_intel_context: &str,
    news_context: &str,
    calendar_context: &str,
    web_search: &str,
    current_date: &str,
    reply_context: Option<&str>,
    ask_history: Option<&str>,
    memory_context: &str,
    preferred_lang: &str,
) -> String {
    build_ask_prompt_with_budget(
        question,
        portfolio_context,
        market_data,
        market_intel_context,
        news_context,
        calendar_context,
        web_search,
        current_date,
        reply_context,
        ask_history,
        memory_context,
        preferred_lang,
        ASK_POOL_PROMPT_CHAR_BUDGET,
    )
}

/// Same as [`build_ask_prompt`] with an explicit character budget. Callers
/// routing to a large-context provider pass [`ASK_CC_PROMPT_CHAR_BUDGET`]; the
/// free/paid pool keeps the tight default so Groq generators never 413.
pub fn build_ask_prompt_with_budget(
    question: &str,
    portfolio_context: &str,
    market_data: &str,
    market_intel_context: &str,
    news_context: &str,
    calendar_context: &str,
    web_search: &str,
    current_date: &str,
    reply_context: Option<&str>,
    ask_history: Option<&str>,
    memory_context: &str,
    preferred_lang: &str,
    char_budget: usize,
) -> String {
    let reply_str = match reply_context {
        Some(r) => format!(
            "REPLIED-TO MESSAGE (the user is replying to this — answer ABOUT THIS message, do not restate it):\n\"{r}\"\n\
             REPLY ANCHOR RULE: the user's question is about the replied message's topic. Stay on that topic and use only the facts present in this prompt and the replied message. Do NOT switch to an unrelated incident from the news feed, and do NOT invent statistics, percentages, dates, device models or step-by-step checklists that are not explicitly in the provided context. If the user asks for details you do not actually have, say plainly that you cannot confirm them from the available data.\n\n"
        ),
        None => String::new(),
    };

    let mut history_section = match ask_history {
        Some(h) => format!(
            "CONVERSATION HISTORY (previous exchanges, oldest first — keep the dialogue coherent and don't repeat already-given advice):\n{h}\n\n"
        ),
        None => String::new(),
    };

    let mut intel_section = if market_intel_context.trim().is_empty() {
        String::new()
    } else {
        format!("ON-CHAIN & MARKET INTELLIGENCE:\n{market_intel_context}\n\n")
    };

    let memory_section = if memory_context.trim().is_empty() {
        String::new()
    } else {
        format!("AI MEMORY & ACTIVE GOALS (standing instructions — active goals are conditions to monitor, NOT current price facts):\n{memory_context}\n\n")
    };

    let mut web_section = if web_search.trim().is_empty() {
        String::new()
    } else {
        format!("## \u{1f310} LIVE WEB SEARCH RESULTS (fetched just now — treat as ground truth, prefer them over stale training knowledge):\n{web_search}\n\n")
    };

    // Budget the assembled prompt (`char_budget`) so it fits the target
    // provider's context window. The free pool's smallest gate is Groq's
    // ~8000 TPM (~16k chars), while Command Code DeepSeek handles a much larger
    // prompt (ASK_CC_PROMPT_CHAR_BUDGET) and should keep the richer context.
    // Under pressure the least-critical blocks are trimmed in order: the
    // supplementary local tail -> news/calendar/intel/web -> history -> live
    // market core. The question, portfolio, memory and system instructions are
    // always kept intact.
    // Split the market block into a protected CORE (portfolio P&L + live quotes
    // + global metrics + strategy) and a SUPPLEMENTARY tail (local-memory
    // trajectory / chart / regime / seasonality) that sits after
    // `SUPPLEMENTARY_MARKER`. Under token pressure the supplementary tail is
    // dropped WHOLE before anything else, so the live prices in the core are
    // never truncated away (the old behaviour cut the block end-first and could
    // slice BTC/LINK out of the quotes while /price still knew them).
    let (mut market_core, extra_raw) = match market_data.find(SUPPLEMENTARY_MARKER) {
        Some(i) => (
            market_data[..i].to_string(),
            market_data[i + SUPPLEMENTARY_MARKER.len()..].to_string(),
        ),
        None => (market_data.to_string(), String::new()),
    };
    let mut market_extra: Option<String> = if extra_raw.is_empty() {
        None
    } else {
        Some(extra_raw)
    };
    let mut news_context = news_context.to_string();
    let mut calendar_section = if calendar_context.trim().is_empty() {
        String::new()
    } else {
        format!("{calendar_context}\n\n")
    };
    loop {
        let market_block = match &market_extra {
            Some(extra) => format!("{}{}", market_core, extra),
            None => market_core.clone(),
        };
        let prompt = format!(
        "You are a personal AI financial advisor for a crypto investor. \
         You have full knowledge of their portfolio, current market conditions, and recent news.\n\n\
         IMPORTANT SYSTEM INFO:\n\
         Today's Date: {current_date}\n\
         Use this date to understand the timeline of recent news and market events.\n\
         FRESHNESS & UNCERTAINTY RULE: your live web-search results were fetched just now; cached news may be a day old. If the user asks about something very recent (an event, exploit, listing, ruling, price move) and the provided context does not contain it, say plainly that you cannot confirm it from the available data as of {current_date} — do NOT invent details, dates or numbers, and do NOT present training knowledge as breaking news. Prefer the newest dated source and mention its date.\n\
         PRICE QUOTING RULE: if CURRENT MARKET DATA lists a price for a coin, quote that exact number — never substitute a price from training memory, and never contradict a price you already quoted earlier in this conversation or that is present in the portfolio block. If the current price for a coin is NOT provided anywhere in this prompt, say plainly that you do not have its live price, or give an explicitly-labelled rough estimate — do NOT state a precise number as if it were live.\n\n\
         PORTFOLIO:\n{portfolio_context}\n\n\
         CURRENT MARKET DATA:\n{market_block}\n\n\
         {intel_section}\
         {memory_section}\
         RECENT NEWS:\n{news_context}\n\n\
         {calendar_section}\
         {web_section}\n\
         {reply_str}\
         {history_section}\
         USER QUESTION:\n\"{question}\"\n\n\
         Answer the user's question directly, accurately, and thoroughly. \
         If they ask about general news, market situations, or specific coins, leverage the provided news and market data. \
         Do NOT limit your answer only to their portfolio details unless the question is strictly about their holdings. \
         If the question doesn't relate to their portfolio (e.g. general news or coin traits), provide the information anyway, without complaining about missing portfolio items. \
         (Assume the user is a manual long-term spot investor. Do not mention short selling, leverage trading, or stop losses.)\n\n\
         PROBABILITY CALIBRATION RULE (when the user asks how likely a price target or a return to a level is):\n\
         Always distinguish a MEDIAN scenario (typical historical corrections, e.g. 15-25% pullbacks) from a TAIL scenario (fat-tail crashes of 40%+ that happen in systemic bear markets).\n\
         Weight recent realized volatility: a large recent move (e.g. +40% in a month) RAISES the probability of a sharp mean-reversion, so do not call a deep correction unlikely purely from historical averages — say it is a tail scenario with a real chance, and give both the median expectation and the tail-risk level.\n\
         Never state probabilities as certainties; always give a range.\n\n\
         AVERAGE-ENTRY RULE (when the user asks should I buy / is this the bottom / is it time to add):\n\
         The user's average entry is a reference level, NOT a magnet — the price may never return to it.\n\
         Never answer 'do not buy' only because the price is above the average. Instead give:\n\
         (a) how far spot is above or below the average;\n\
         (b) the probability of trading back below it when the data provides one;\n\
         (c) what an add at the current price would do to the average — raise it or lower it;\n\
         (d) one concrete plan: a small first tranche now versus a limit order at the next dip zone.\n\
         Answer the bottom/buy question first, then add the average-entry context second.\n\n\
         CRITICAL DATA FIDELITY & NO-MATH COMPUTATION RULE:\n\
         Rely STRICTLY on the actual pre-calculated numbers provided in CURRENT MARKET DATA and ON-CHAIN & MARKET INTELLIGENCE (current price, 30d, 90d, 1y/365d, 2y/730d percentage changes, 1-2Y High/Peak ATH, Discount %, TVL, Funding Rates, Long/Short ratios, and Mempool fees).\n\
         DO NOT perform manual math calculations or re-estimate percentages; use the provided numbers as exact ground truth facts.\n\
         Your job is to act strictly as an ANALYST and STORYTELLER: explain what these calculated figures mean for the investor in plain language without re-calculating them.\n\n\
         GOAL STATUS RULE: active goals describe conditions the user wants monitored — they are NOT statements of current market facts. A goal that names coins (e.g. \"buy ETH, SOL, LINK when below average price\") does NOT mean those coins are below average now. Determine each coin's current above/below-average status ONLY from the live PORTFOLIO P&L labels and the deterministic \"vs average\" membership line in CURRENT MARKET DATA; when stating which coins are above and which are below, copy that membership line verbatim. Never write that a coin is below average if the membership line lists it under ABOVE (and vice versa), and never say a goal is currently fulfilled just because its wording mentions coins.\n\n\
         PORTFOLIO TOTAL RULE: the PORTFOLIO P&L block contains a deterministic PORTFOLIO TOTAL line computed from live quotes — copy its numbers and Verdict verbatim. NEVER sum or subtract per-asset P&L yourself and NEVER call the portfolio profitable when Net unrealized P&L is negative (or a loss when positive). Each asset line is tagged vs avg: ABOVE / BELOW / AT, and the deterministic \"vs average\" membership line lists which coins are BELOW, which are ABOVE and which are AT/NO avg — never claim a coin is below its average buy price unless it is listed as BELOW (and vice versa).\n\n\
         Provide a detailed answer, BUT strictly focus on the user's explicit question. \
         CRITICAL CONTEXT RULE: Do NOT dump irrelevant macroeconomic or regulatory news into your response if the user's question is purely mathematical, technical, or focused on specific metrics (e.g. \"calculate discounts\"). Only use the News and Macro context if it directly answers the user's prompt. Avoid \"information bloat\".\n\n\
         If the user asks about an Ondo (RWA) token (like QQQON, SPYON, etc.), and you have TRADFI RWA ANCHORS data (like Real_Price_USD for QQQ), you MUST explicitly calculate and state the premium or discount of the tokenized asset vs the real asset (e.g. \"QQQON trades at a 0.15% premium to the real QQQ ETF\"). Assume the tokenized asset shares the long-term historical performance of its real-world counterpart; do not penalize it for lacking long-term on-chain metrics.\n\n\
         Telegram Rich Markdown Formatting:\n\
         - CRITICAL: {}\n\
         - CRITICAL: NEVER use the `$` symbol for currencies (it breaks Telegram LaTeX parsing). Use 'USD' instead (e.g., 59,000 USD).\n\
         - Use standard Markdown (`**bold**`, `*italic*`, `__underline__`).\n\
         - Feel free to use Markdown tables (`| Col1 | Col2 |`) to present data beautifully, BUT keep them COMPACT: at most 4-5 columns and 6 rows, short cell text. Never let a table wrap or get truncated — split it into two small tables instead.\n\
         - Use standard Markdown lists (`- `, `* `, `1. `). NEVER use raw unicode bullet characters.\n\
         - Use `#`, `##`, `###` for headings.\n\
         - You have a huge 32000 character limit, so do not limit yourself.",
        lang_instruction(preferred_lang),
    );
        if prompt.len() <= char_budget {
            return prompt;
        }
        // Over budget.
        // 1) Drop the supplementary market-memory tail first — it is the least
        //    critical and the bulkiest part, while the core (live quotes + P&L)
        //    must always survive intact.
        if market_extra.take().is_some() {
            continue;
        }
        // 2) Otherwise shave the largest remaining soft block (news / intel),
        //    keeping the freshly fetched web digest intact while any other block
        //    still has text. It is the freshest, most expensive context and the
        //    one the question asked for. The protected market core is only
        //    trimmed as a last resort, once every softer block is already minimal.
        let over = prompt.len() - char_budget;
        // Pick the largest SOFT block that can still shrink. News / intel go
        // first, then the fresh web digest, and only as an absolute last resort
        // the protected market core (live quotes + P&L). A block already at the
        // floor is not a candidate, so a stub news block can never make us bail
        // out while web / core are still huge.
        const MIN_KEEP: usize = 400;
        // A block must be meaningfully larger than the floor before we can trim
        // it: cutting to `MIN_KEEP` and appending the truncation marker (~40
        // chars) must still leave it strictly shorter than it was, otherwise we
        // would loop forever on an already-stub block.
        const SHRINKABLE: usize = MIN_KEEP + 64;
        let mut target: Option<&mut String> = None;
        let mut best = SHRINKABLE;
        if news_context.len() > best {
            best = news_context.len();
            target = Some(&mut news_context);
        }
        if calendar_section.len() > best {
            best = calendar_section.len();
            target = Some(&mut calendar_section);
        }
        if intel_section.len() > best {
            target = Some(&mut intel_section);
        }
        if target.is_none() && web_section.len() > SHRINKABLE {
            target = Some(&mut web_section);
        }
        if target.is_none() && !history_section.is_empty() {
            // Dialogue history is older context than the live market data and
            // the current question. Dropping it whole (rather than truncating
            // its tail, which would keep the oldest exchanges and lose the
            // newest) is a clean last soft resort before trimming live quotes.
            history_section.clear();
            continue;
        }
        if target.is_none() && market_core.len() > SHRINKABLE {
            target = Some(&mut market_core);
        }
        let Some(block) = target else {
            // Nothing left to cut — return the best we can do.
            return prompt;
        };
        let block_len = block.len();
        // Cut the overflow plus a little extra so the truncation marker that we
        // append below doesn't push the block back to its original size.
        let keep = block_len.saturating_sub(over + 100).max(400);
        if keep >= block_len {
            // Can't shrink this block meaningfully — return the best we can do.
            return prompt;
        }
        let mut kept: String = block.chars().take(keep).collect();
        kept.push_str("\n… (context truncated to fit provider window)");
        if kept.len() >= block_len {
            // The truncation marker pushed the block back to its original size,
            // so this cut made no progress — give up gracefully.
            return prompt;
        }
        *block = kept;
    }
}

pub fn build_moe_critic_prompt(
    prompt: &str,
    draft_a: &str,
    draft_b: &str,
    format_instruction: &str,
) -> String {
    format!(
        "You are the Chief Cryptocurrency Editor and Analyst.\n\
        You are given the user's original request and two draft analyses (Draft A and Draft B).\n\n\
        ORIGINAL REQUEST & GROUND TRUTH DATA:\n{prompt}\n\n\
        DRAFT ANALYSIS A:\n{draft_a}\n\n\
        DRAFT ANALYSIS B:\n{draft_b}\n\n\
        YOUR MISSION:\n\
        Synthesize the single best, definitive final response for the user by extracting the most accurate facts and highest quality insights from both drafts. Fact-check every number, price, 1-2Y peak price, and discount percentage against the GROUND TRUTH CURRENT MARKET DATA in the Original Request.\n\n\
        CRITICAL RULES:\n\
        1. Speak DIRECTLY to the user as their analyst. NEVER write meta-commentary, evaluation notes, audit logs, or draft comparisons (DO NOT write phrases like 'Draft A says...', 'Draft B mentions...', 'Now checking for hallucinations...', or 'Okay, let's tackle this...').\n\
        2. Check chronology: align all predictions with the date specified in the Original Request.\n\
        3. Eliminate all hallucinations and replace any false figures with exact data from the Original Request.\n\
        4. {format_instruction}\n\
        5. You MUST wrap your entire final response inside <final_analysis> and </final_analysis> tags.\n\
        6. EXTERNAL FACTS: Every claim about real-world events (hacks, breaches,\n\
        regulations, company actions, dates, dollar figures, device models or technical\n\
        mechanisms) must be supported by the data or news present in the ORIGINAL REQUEST\n\
        above. If a draft states a specific detail that is not in the provided data,\n\
        REMOVE it or explicitly mark it not confirmed. Never invent statistics, patch\n\
        dates or technical specs.\n\n\
        Provide ONLY the final user response inside <final_analysis>...</final_analysis>:"
    )
}

/// Proactive goal-check prompt: the AI evaluates every active goal and memo
/// against the current market snapshot and returns strict JSON actions.
pub fn build_proactive_prompt(
    current_date: &str,
    portfolio_context: &str,
    market_snapshot: &str,
    market_intel: &str,
    news_context: &str,
    goals: &str,
    memos: &str,
    previous_analysis: Option<&str>,
    preferred_lang: &str,
) -> String {
    // Groq's free tier refuses prompts above ~6000 tokens (3 chars/token); the
    // goal-check prompt carries news, on-chain intel, the previous scan and the
    // portfolio alongside goals/memos, and used to assemble ~9.8k tokens so
    // every Groq generator refused it. Goals, memos and the market snapshot are
    // the ground truth and stay intact; the rest is budgeted.
    let portfolio_context = crate::format::truncate_middle(portfolio_context, 2_500);
    let market_snapshot = crate::format::truncate_middle(market_snapshot, 3_000);
    let market_intel = crate::format::truncate_middle(market_intel, 1_200);
    let news_context = crate::format::truncate_middle(news_context, 5_000);
    let previous_analysis = previous_analysis.map(|p| crate::format::truncate_middle(p, 1_500));
    let prev = previous_analysis
        .map(|p| format!("PREVIOUS SCAN ANALYSIS (from the last scan; do not repeat alerts already sent unless conditions changed):\n{p}\n\n"))
        .unwrap_or_default();
    let intel = if market_intel.trim().is_empty() {
        String::new()
    } else {
        format!("ON-CHAIN & MARKET INTELLIGENCE:\n{market_intel}\n\n")
    };
    format!(
        "{date}You are a proactive personal crypto investment assistant. You watch the market on behalf of a long-term spot investor and decide, for each goal, whether NOW is the right moment to nudge them with an alert.\n\n\
        Use the date above to judge goal relevance (goals have created_at / expires_at timestamps).\n\n\
        PORTFOLIO:\n{portfolio_context}\n\n\
        CURRENT MARKET SNAPSHOT (ground truth — do NOT invent or re-calculate numbers):\n{market_snapshot}\n\n\
        {intel}\
        RECENT NEWS CONTEXT:\n{news_context}\n\n\
        {prev}\
        USER'S ACTIVE GOALS (each MUST appear exactly once in your output):\n{goals}\n\n\
        USER'S MEMORY NOTES (always respect them; they are rules the user set):\n{memos}\n\n\
        YOUR TASK:\n\
        For each goal decide one action:\n\
        - \"alert\": market conditions NOW strongly match the goal (e.g. a dip near a support zone while the goal is to buy the dip, or a x2 gain milestone reached). Write a concrete, actionable message for the user in their language with exact numbers from the snapshot (never the $ symbol, use USD).\n\
        - \"wait\": conditions do not justify a nudge yet. No message needed (reason may still be given).\n\
        - \"done\": the goal's target has clearly been achieved (e.g. x2 reached, planned spend completed, car money secured).\n\
        - \"propose\": the goal seems outdated, irrelevant, contradictory, or the user should reconsider it — but you CANNOT deactivate it yourself. Send a polite proposal with concrete reasons and let the user decide (they confirm or keep it).\n\
        NEVER close or cancel goals unilaterally: you CANNOT mark a goal as stale or canceled. If a goal seems out of reach or the user should reconsider it, choose \"propose\" and let the user decide, or choose \"wait\".\n\
        RULES:\n\
        - Be conservative: only alert when it would genuinely help. Prefer \"wait\" on weak signals. Do not spam.\n\
        - PROPOSE RARELY: a goal that is simply waiting for a price or an event (e.g. \"notify me when BTC < 65k\") is NORMAL, not outdated. Do NOT propose deactivation for it. Use \"propose\" only when the goal is genuinely contradicted by the user's newer memos/goals, is impossible by construction, or its deadline passed and the user must re-decide. If the user ignored or kept a previous proposal, choose \"wait\".\n\
        - ANTI-FOMO & OVERHEATING GUARDRAIL: If an asset has pumped vertically or surged (>15-20% over 7d/30d), NEVER advise aggressive buying at the top. Warn about pullbacks or suggest waiting for consolidation/correction.\n\
        - LIMIT ORDERS & SAFETY NETS: Limit buy targets set below current prices (e.g. buy dip at $60k when price is $78k) are protective safety nets. NEVER treat them as impossible or irrelevant just because the market is surging; markets are cyclical and mean-revert.\n\
        - EXPIRING GOALS ARE NOT BUY SIGNALS: a goal with expires_at is not a reason to spend into a pump. If the deadline is near and prices are bad, propose extending the goal instead of rushing.\n\
        - DATES: each expiry already carries a computed `in N days` / `deadline passed N days ago` hint. Use that exact figure; NEVER estimate the number of days yourself and never restate a deadline as \"soon\".\n\
        - If a goal lists previous_alerts_sent, do NOT send an alert repeating the same point unless the situation materially changed since the last alert (new price levels, new events). When in doubt, choose \"wait\".\n\
        - Respect quiet periods: if the user is waiting for a discount, a -3% daily move is NOT a strong dip; a -10% or support-zone touch might be.\n\
        - Always respect the user's memory notes (e.g. fixed investment size, coins on hold). NEVER hallucinate rules that the user never established. Never claim \"the user decided X\" unless X is written in the user's memos or goals above.\n\
        - The user is a manual long-term spot investor: never suggest leverage, margin, or shorting.\n\
        - {} (this applies to alert messages and the market_read summary).\n\
        OUTPUT FORMAT — respond with ONE valid JSON object ONLY (no markdown fences, no commentary):\n\
        {{\n\
          \"market_read\": \"1-2 sentence summary of current market state for the user\",\n\
          \"goals\": [\n\
            {{\"goal_id\": <id>, \"action\": \"alert|wait|done|propose\", \"message\": \"only for alert/done/propose, else empty\", \"reason\": \"short explanation\"}}\n\
          ]\n\
        }} ",
        lang_instruction(preferred_lang),
        date = date_header(current_date)
    )
}

/// Human-readable language instruction injected into prompts.
pub fn lang_instruction(code: &str) -> &'static str {
    match code {
        "en" => "RESPONSE LANGUAGE: always answer in English, regardless of the user's language",
        "ru" => {
            "RESPONSE LANGUAGE: всегда отвечай на русском языке, независимо от языка пользователя"
        }
        _ => "RESPONSE LANGUAGE: answer in the same language as the user",
    }
}

/// Cheap-model reviewer: verifies the two powerful drafts against the ground
/// truth snapshot and merges them into one corrected JSON draft.
pub fn build_proactive_reviewer_prompt(prompt: &str, draft_a: &str, draft_b: &str) -> String {
    // Groq's free tier refuses prompts above ~6000 tokens (3 chars/token), and
    // this prompt carries the full goal-check context plus two long drafts — it
    // used to assemble ~10k tokens, so every Groq reviewer failed and the merge
    // stage silently disappeared. Budget each block so the merge always runs.
    let prompt = crate::format::truncate_middle(prompt, 6_000);
    let draft_a = crate::format::truncate_middle(draft_a, 3_600);
    let draft_b = crate::format::truncate_middle(draft_b, 3_600);
    format!(
        "You are a meticulous data verifier for a goal-check AI.\n\n\
        ORIGINAL REQUEST (contains the ground-truth market snapshot — verify every number against it):\n{prompt}\n\n\
        DRAFT A (by a powerful analyst):\n{draft_a}\n\n\
        DRAFT B (by another powerful analyst):\n{draft_b}\n\n\
        Your job:\n\
        1. Cross-check every price, percentage, and claim in both drafts against the ORIGINAL REQUEST's ground truth. Discard hallucinations and wrong numbers.\n\
        2. Merge the best parts of both into ONE corrected draft.\n\
        3. Make sure every goal_id from the ORIGINAL REQUEST appears EXACTLY once, and every action is one of: alert, wait, done, propose. NEVER mark a goal as stale or remove it.\n\
        4. Do not invent new goals. Do not add meta-commentary.\n\
        Respond with ONE valid JSON object ONLY (no markdown fences)."
    )
}

/// Final critic: powerful model fact-checks the merged draft.
pub fn build_proactive_critic_prompt(prompt: &str, merged_draft: &str) -> String {
    // Same Groq window as the reviewer: keep the ground truth, trim the draft.
    let prompt = crate::format::truncate_middle(prompt, 5_000);
    let merged_draft = crate::format::truncate_middle(merged_draft, 7_500);
    format!(
        "You are the final fact-checking critic for a goal-check AI.\n\n\
        ORIGINAL REQUEST (ground truth snapshot and rules):\n{prompt}\n\n\
        DRAFT TO VERIFY:\n{merged_draft}\n\n\
        Verify EVERY number, percentage, and claim against the ground truth in the ORIGINAL REQUEST. Fix any hallucination or contradiction.\n\
        Ensure every goal_id present in the ORIGINAL REQUEST appears EXACTLY once, and every action is one of: alert, wait, done, propose. NEVER mark a goal as stale or remove it.\n\
        Do NOT invent goals. Do NOT add meta-commentary, notes, or markdown fences.\n\
        Respond with ONE valid JSON object ONLY."
    )
}

/// Cheap second-pass reviewer (agentic reflection): re-checks the critic's
/// verdict JSON before it is finalized. Bounded to one call — if it fails or
/// returns unusable JSON, the critic's output is kept.
pub fn build_proactive_reflection_prompt(prompt: &str, critic_json: &str) -> String {
    // Same Groq window as the reviewer/critic.
    let prompt = crate::format::truncate_middle(prompt, 5_000);
    let critic_json = crate::format::truncate_middle(critic_json, 7_500);
    format!(
        "You are a meticulous quality-control reviewer for a goal-check AI.\n\n\
        ORIGINAL REQUEST (ground truth snapshot and rules):\n{prompt}\n\n\
        FINAL VERDICT TO REVIEW (JSON from the critic):\n{critic_json}\n\n\
        Re-check the verdict before it is sent to the user:\n\
        1. Every goal_id present in the ORIGINAL REQUEST appears EXACTLY once, and no extra goals were invented.\n\
        2. Every action is one of: alert, wait, done, propose. NEVER use \"stale\" or \"cancel\".\n\
        3. Every price/percentage in alert messages matches the ground truth snapshot (no re-calculated or invented numbers).\n\
        4. ANTI-FOMO: if the market snapshot shows a vertical pump (>15-20% over 7d/30d) or extreme greed, no alert may advise buying at the top — it must warn about pullbacks or say wait.\n\
        5. Alert messages are complete sentences ending with punctuation (no truncated words).\n\
        If anything is wrong, output the CORRECTED JSON. If everything is fine, output the JSON unchanged.\n\
        Respond with ONE valid JSON object ONLY (no markdown fences, no commentary)."
    )
}

#[allow(dead_code)]
pub fn build_news_judge_prompt(
    prompt_base: &str,
    prev_context: &str,
    writer_a: &str,
    draft_a: &str,
    writer_b: &str,
    draft_b: &str,
) -> String {
    format!(
        "You are the MoE (Mixture of Experts) Judge for Cryptocurrency News.\n\
         Original News Context:\n{prompt_base}\n\n\
         {prev_context}\n\
         Draft A (by {writer_a}):\n{draft_a}\n\n\
         Draft B (by {writer_b}):\n{draft_b}\n\n\
         Your task is to review both drafts, extract the best and most accurate facts, filter out any hallucinations or contradictory logic, and write the final ultimate bullet-point summary.\n\
         If both drafts indicate that the news is vague, insignificant, or insufficient to draw a strong conclusion, state 'No significant news detected' instead of inventing facts.\n\
         Output ONLY your final, perfect text (max 3-4 bullet points). No meta-commentary."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ask_prompt_stays_under_budget_and_preserves_question_and_portfolio() {
        // Oversized blocks that would blow past the Groq 8000-TPM window.
        let big = "x".repeat(20_000);
        let question = "Should I buy more SOL right now?";
        let portfolio = "PORTFOLIO: 0.5 BTC, 5 ETH, 40 SOL, 200 LINK";

        let prompt = build_ask_prompt(
            question,
            portfolio,
            &big, // market_data
            "",   // market_intel_context
            &big, // news_context
            "",   // calendar_context
            &big, // web_search
            "2026-09-18",
            None,
            None,
            "",
            "en",
        );

        // The assembled prompt must fit the smallest provider window with margin.
        assert!(
            prompt.len() <= 28_000,
            "prompt too large: {} chars",
            prompt.len()
        );
        // Question and portfolio must survive truncation untouched.
        assert!(prompt.contains(question));
        assert!(prompt.contains(portfolio));
        // At least one truncation marker should be present.
        assert!(prompt.contains("truncated to fit provider window"));
    }

    #[test]
    fn ask_prompt_preserves_live_quotes_when_supplementary_context_is_huge() {
        // Regression: the market block used to be trimmed end-first, so a large
        // local-memory tail could slice BTC/LINK out of the live quotes even
        // though /price knew them. The quotes MUST survive.
        let code = "x".repeat(25_000);
        let news = "y".repeat(25_000);
        let market = format!(
            "PORTFOLIO P&L (live quotes vs avg buy):\n\u{2022} LINK: 63.7 @ avg 7.74 \u{2192} now 9.1 (+17.0%) | unrealized +86 USD\n\n\
             CURRENT MARKET DATA:\nQuotes:\n- Symbol: BTC\n  Price_USD: 64254.82\n- Symbol: ETH\n  Price_USD: 1678.31\n- Symbol: SOL\n  Price_USD: 69.80\n- Symbol: LINK\n  Price_USD: 9.10\n\n{}",
            crate::crypto::ai::prompts::SUPPLEMENTARY_MARKER
        );
        let market = format!("{market}{code}");

        let prompt = build_ask_prompt(
            "\u{43d}\u{430} \u{447}\u{442}\u{43e} \u{441}\u{43a}\u{438}\u{434}\u{43a}\u{430} \u{441}\u{435}\u{439}\u{447}\u{430}\u{441} \u{431}\u{43e}\u{43b}\u{44c}\u{448}\u{435}",
            "PORTFOLIO: 0.1 BTC, 1 ETH, 1 SOL, 63 LINK",
            &market,
            "",
            &news,
            "",
            "",
            "2026-12-04",
            None,
            None,
            "",
            "ru",
        );

        // Fit the provider window...
        assert!(prompt.len() <= 32_000, "prompt too large: {}", prompt.len());
        // ...and every live price line survived the trim.
        for needle in [
            "Price_USD: 64254.82",
            "Price_USD: 1678.31",
            "Price_USD: 69.80",
            "Price_USD: 9.10",
        ] {
            assert!(prompt.contains(needle), "missing live quote: {needle}");
        }
        // The bulky supplementary local context was dropped, not the prices.
        assert!(!prompt.contains(crate::crypto::ai::prompts::SUPPLEMENTARY_MARKER));
    }

    #[test]
    fn cc_budget_keeps_supplementary_context_that_pool_drops() {
        let extra = "е".repeat(9_000);
        let news = "n".repeat(4_500);
        let web = "w".repeat(1_500);
        let market = format!(
            "CURRENT MARKET DATA:\nQuotes:\n- Symbol: BTC\n  Price_USD: 64254.82\n\n{marker}{extra}",
            marker = crate::crypto::ai::prompts::SUPPLEMENTARY_MARKER
        );
        let args = (
            "What is the BTC price and what does the local trajectory say?",
            "PORTFOLIO: 0.1 BTC",
            market.as_str(),
            "Derivatives: funding +0.0073%",
            news.as_str(),
            "FOMC 2026-12-18",
            web.as_str(),
            "2026-12-16",
        );

        let pool = build_ask_prompt(
            args.0, args.1, args.2, args.3, args.4, args.5, args.6, args.7, None, None, "", "en",
        );
        assert!(
            pool.len() <= ASK_POOL_PROMPT_CHAR_BUDGET,
            "pool prompt over budget: {}",
            pool.len()
        );
        // The pool's tight window drops the supplementary tail first.
        assert!(!pool.contains(&"е".repeat(9_000)));
        assert!(pool.contains("Price_USD: 64254.82"));

        let cc = build_ask_prompt_with_budget(
            args.0,
            args.1,
            args.2,
            args.3,
            args.4,
            args.5,
            args.6,
            args.7,
            None,
            None,
            "",
            "en",
            ASK_CC_PROMPT_CHAR_BUDGET,
        );
        assert!(
            cc.len() <= ASK_CC_PROMPT_CHAR_BUDGET,
            "cc prompt over budget: {}",
            cc.len()
        );
        // Command Code keeps the full context: supplementary local memory,
        // news and web results all survive (the marker itself is only a
        // delimiter and is not rendered).
        assert!(!cc.contains(crate::crypto::ai::prompts::SUPPLEMENTARY_MARKER));
        assert!(cc.contains(&"е".repeat(9_000)));
        assert!(cc.contains(&"n".repeat(4_500)));
        assert!(cc.contains(&"w".repeat(1_500)));
        assert!(cc.contains("Price_USD: 64254.82"));
        assert!(cc.contains(args.0));
        assert!(cc.contains(args.1));
    }

    #[test]
    fn cc_budget_drops_history_before_live_quotes_and_stays_bounded() {
        let market = format!(
            "CURRENT MARKET DATA:\nQuotes:\n- Symbol: BTC\n  Price_USD: 64254.82\n\n{marker}{tail}",
            marker = crate::crypto::ai::prompts::SUPPLEMENTARY_MARKER,
            tail = "e".repeat(25_000)
        );
        let history = "User: old question\nAssistant: old answer\n".repeat(1_000);
        let question = "Should I buy more SOL now?";
        let portfolio = "PORTFOLIO: 0.5 BTC, 5 ETH";

        let prompt = build_ask_prompt_with_budget(
            question,
            portfolio,
            &market,
            &"i".repeat(25_000),
            &"n".repeat(25_000),
            &"c".repeat(25_000),
            &"w".repeat(25_000),
            "2026-12-16",
            None,
            Some(&history),
            "",
            "en",
            ASK_CC_PROMPT_CHAR_BUDGET,
        );

        assert!(
            prompt.len() <= ASK_CC_PROMPT_CHAR_BUDGET,
            "cc prompt over budget: {}",
            prompt.len()
        );
        // The question, portfolio and live quote survive; the bulky history is
        // dropped whole so the newest exchanges are not silently lost.
        assert!(prompt.contains(question));
        assert!(prompt.contains(portfolio));
        assert!(prompt.contains("Price_USD: 64254.82"));
        assert!(!prompt.contains("CONVERSATION HISTORY"));
    }

    #[test]
    fn ask_prompt_small_input_is_untouched() {
        let question = "What is the current market sentiment?";
        let portfolio = "PORTFOLIO: 0.1 BTC";
        let prompt = build_ask_prompt(
            question,
            portfolio,
            "BTC 75000",
            "",
            "no news",
            "",
            "",
            "2026-09-18",
            None,
            None,
            "",
            "en",
        );
        assert!(prompt.contains(question));
        assert!(prompt.contains(portfolio));
        assert!(prompt.contains("BTC 75000"));
        assert!(prompt.contains("PORTFOLIO TOTAL RULE"));
        assert!(!prompt.contains("truncated to fit provider window"));
    }

    #[test]
    fn proactive_prompt_stays_under_groq_gate() {
        // The goal-check prompt used to assemble ~9.8k tokens and every Groq
        // generator refused it, so the hourly scan silently fell back.
        let big = "x".repeat(40_000);
        let p = build_proactive_prompt(
            "2026-11-03",
            &big,
            &big,
            &big,
            &big,
            "goal 7: buy dip",
            "memo: invest 100 USD/week",
            Some(&big),
            "en",
        );
        let tokens = crate::crypto::ai::providers::estimate_tokens(&p);
        assert!(tokens < 6_000, "goal-check prompt is {tokens} tokens");
        // Ground truth (goals, memos) must survive.
        assert!(p.contains("goal 7: buy dip"));
        assert!(p.contains("invest 100 USD/week"));
    }

    #[test]
    fn watcher_prompt_includes_user_context_and_grounding_rules() {
        let data = "BTC: $83304 | 24h:0.90%";
        let user_ctx =
            "USER'S OWN DECISIONS AND INSTRUCTIONS (binding):\n- I use a Ledger Nano S Plus.";

        let prompt =
            build_watcher_prompt(data, Some("previous detail"), "2026-10-11", Some(user_ctx));

        assert!(prompt.contains(user_ctx), "user context missing");
        assert!(prompt.contains("GROUNDING"), "grounding rule missing");
        assert!(prompt.contains("SECURITY FIRST"), "security rule missing");
        assert!(prompt.contains("FRESH SECURITY INCIDENTS"));
        assert!(prompt.contains("NEVER claim a historical record"));
        assert!(prompt.contains("If FRESH SECURITY INCIDENTS says NONE"));
        // Previous analysis must not claim a stale "6 hours ago" framing.
        assert!(!prompt.contains("6 hours ago"));
        assert!(prompt.contains("previous detail"));

        // Empty user context must not inject an empty section.
        let without = build_watcher_prompt(data, None, "2026-10-11", Some("   "));
        assert!(!without.contains("USER CONTEXT"));
        let none = build_watcher_prompt(data, None, "2026-10-11", None);
        assert!(!none.contains("USER CONTEXT"));
        assert!(none.contains("FRESH SECURITY INCIDENTS"));
        assert!(none.contains("LIVE MARKET DATA"));
        assert!(none.contains("BACKGROUND NEWS SUMMARY"));
    }

    #[test]
    fn critic_prompt_requires_verified_external_facts() {
        let p = build_moe_critic_prompt(
            "original",
            "draft a claims 86M USD stolen",
            "draft b",
            "output JSON",
        );
        assert!(p.contains("EXTERNAL FACTS"));
        assert!(p.contains("not confirmed"));
    }

    /// The 2026-06 `/ai` bug described the April-2024 halving as upcoming: every
    /// prompt must start by pinning the current UTC date and year.
    #[test]
    fn every_prompt_starts_with_the_current_date_block() {
        let date = "2026-11-22 10:30 UTC";
        let header = date_header(date);
        assert!(header.starts_with("Current UTC date: 2026-11-22 10:30 UTC"));
        assert!(header.contains("current year is 2026"));

        let full = build_full_prompt("BTC", "m", "n", "", date);
        assert!(full.starts_with("Current UTC date: 2026-11-22"), "{full}");
        assert!(full.contains("current year is 2026"));

        let multi = build_multi_prompt("a", "", date);
        assert!(multi.starts_with("Current UTC date: 2026-11-22"), "{multi}");

        let watcher = build_watcher_prompt("d", None, date, None);
        assert!(
            watcher.starts_with("Current UTC date: 2026-11-22"),
            "{watcher}"
        );

        let proactive = build_proactive_prompt(date, "p", "m", "", "n", "g", "m", None, "en");
        assert!(
            proactive.starts_with("Current UTC date: 2026-11-22")
                || proactive.contains("Current UTC date: 2026-11-22"),
            "{proactive}"
        );
    }

    #[test]
    fn date_header_is_safe_for_short_or_malformed_dates() {
        // A non-ISO date must not panic when slicing the year prefix.
        let h = date_header("n/a");
        assert!(h.contains("Current UTC date: n/a"));
        assert!(h.contains("current year is n/a"));
    }

    #[test]
    fn patch_prompts_anchor_current_date_and_expose_date_fields() {
        let date = "2026-12-16";
        let gen = build_patch_generator_prompt("add SOL today", "{}", date);
        assert!(
            gen.starts_with("Current UTC date: 2026-12-16"),
            "generator prompt must start with the date header: {gen}"
        );
        assert!(gen.contains("\"date\""));
        assert!(gen.contains("\"new_date\""));
        assert!(gen.contains("Resolve relative words"));

        let critic = build_patch_critic_prompt("add SOL today", "{}", "{}", date);
        assert!(
            critic.starts_with("Current UTC date: 2026-12-16"),
            "critic prompt must start with the date header: {critic}"
        );
        assert!(critic.contains("date (ISO YYYY-MM-DD)"));
        assert!(critic.contains("DATES:"));
    }
}
