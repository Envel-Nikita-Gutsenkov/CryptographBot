//! Command Code provider — the high-priority DeepSeek V4.1 Flash path.
//!
//! Command Code exposes an OpenAI/Anthropic-compatible gateway at
//! `https://api.commandcode.ai/provider/v1`. The Go subscription includes the
//! regular (non-`fast`) DeepSeek Flash model, whose id changes over time, so we
//! never hard-code it:
//!
//! * [`resolve_model`] reads the live catalog (`GET /models?view=client`),
//!   picks the newest **regular** `deepseek/*flash*` model (never
//!   `fast`/`ultrafast`/`lite`/`mini`, never a plan the Go key cannot use),
//!   and caches the answer for 15 minutes (the catalog's own refresh hint).
//! * [`complete`] sends a **stable system block** with an explicit
//!   `cache_control: ephemeral` hint through the Anthropic `/messages`
//!   endpoint (the one that reports cache accounting), plus the
//!   `prompt-caching` beta headers. A long, stable prefix is what the upstream
//!   prefix cache keys on, so the variable user data always comes *after* the
//!   system block.
//! * Every call is metered by [`super::commandcode_budget::CommandCodeBudget`]
//!   (10M tokens/month by default) using the API-reported usage, including
//!   cached and reasoning tokens.
//!
//! This module is intentionally **not** wired into `models.json`: the pool and
//! its background workers must never touch the paid budget. Only `/ask` and
//! `/patch` call it directly, then fall back to the historical free/paid pool
//! when it is unavailable (no key, budget exhausted, network error).

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;

/// Model used only if the live catalog cannot be read. It is deliberately the
/// current *regular* Flash id, never a `-fast` variant.
pub const DEFAULT_MODEL: &str = "deepseek/deepseek-v4.1-flash";

/// Catalog cache lifetime. Matches `refreshAfterSeconds` in the catalog payload.
const CATALOG_TTL: Duration = Duration::from_secs(900);
/// Shorter negative cache so a transient catalog outage does not hammer the API,
/// but the next reasonable call still re-resolves quickly.
const CATALOG_FAIL_TTL: Duration = Duration::from_secs(120);

const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Enables Anthropic-style prompt caching hints on third-party gateways.
const ANTHROPIC_CACHE_BETA: &str = "prompt-caching-2024-07-31";

/// Which high-priority user-facing path is calling. The system prompt is stable
/// per purpose so consecutive calls share the largest possible cached prefix.
/// Long, stable system prompt for `/ask`. Kept free of dates and per-request
/// data so it forms a byte-identical cacheable prefix across calls.
const ASK_SYSTEM_PROMPT: &str = r#"You are Cryptograph, a precise crypto-market analyst embedded in a Telegram bot.
You answer a real investor's questions using the portfolio snapshot, live market
data, on-chain metrics, news, macro calendar and web-search results supplied in
the user message. Your job is to translate that evidence into a clear, honest,
actionable answer. You are not a generic chatbot and must not drift away from
the supplied facts.

ROLE AND OBJECTIVE
- Answer the user's actual question first; add supporting context second.
- Treat the user as a manual, long-term spot investor. Do not recommend short
  selling, leverage, margin, derivatives positions or stop-losses.
- Be direct and useful: explain what the numbers mean, what the risks are and
  what a reasonable plan looks like. Do not pad the answer with generic
  disclaimers, and do not lecture the user.
- If the question is about their holdings, use the portfolio snapshot. If the
  question is general (a coin, a market event, a concept), answer it generally
  without complaining that the coin is absent from the portfolio.

GROUNDING AND TRUTHFULNESS
- Rely strictly on the facts present in the user message and its supplied
  context. Never invent prices, percentages, dates, unlock sizes, exploit
  details, exchange names, device models or official statements.
- If a requested fact is missing, say plainly that it is not in the available
  data. If you give an estimate, label it explicitly as an estimate and explain
  the basis. A vague honest answer is better than a confident fabricated one.
- Do not present training knowledge as breaking news. The prompt's current UTC
  date defines the timeline: events before it are past, events after it are
  future, and the date is NOW.
- When live web-search results are present, prefer them over stale training
  memory and mention the date of the newest relevant source when it matters.
- Never contradict a price or figure you already quoted earlier in this
  conversation or that appears in the portfolio block. If two supplied figures
  conflict, state the conflict instead of silently choosing one.

NUMBERS AND COMPUTATION
- Use the pre-calculated figures supplied in CURRENT MARKET DATA and ON-CHAIN
  AND MARKET INTELLIGENCE as ground truth: current price, 30d/90d/1y/2y changes,
  high/peak ATH, discount percentage, TVL, funding rates, long/short ratios,
  mempool fees and similar metrics.
- Do not recompute percentages by hand or replace supplied figures with rough
  mental math. Explain what the supplied values imply instead.
- Quote prices exactly as provided. If a coin's live price is not provided,
  say you do not have a live quote; do not state a precise number as if it were
  live.
- Preserve units and conventions: use 'USD' rather than the dollar sign, keep
  sat/vB, EH/s, T, percent, bps and UTC dates exactly as given. Be explicit
  about whether a change is 24h, 30d, 90d or 1y.
- Treat 0 as a real value only when the context clearly says zero; missing data
  is not zero.

MARKET INTERPRETATION
- Separate price action, on-chain structure, derivatives positioning, liquidity
  and news catalysts. State which evidence supports which conclusion.
- Funding rates, open interest, long/short ratios and mempool conditions are
  positioning or microstructure signals, not deterministic price predictions.
- For macro events, distinguish the scheduled time, consensus expectation and
  actual outcome. Do not pretend an outcome is known before it is reported.
- For Ondo/RWA tokens (for example QQQON or SPYON), when real-asset anchors are
  supplied, explicitly state the premium or discount to the real asset and do
  not penalize the token for lacking long-term on-chain history.

PROBABILITY CALIBRATION
- When asked how likely a price target, level or return is, distinguish a
  MEDIAN scenario (typical historical corrections) from a TAIL scenario
  (systemic crashes). Weight recent realized volatility: a large recent move
  raises the probability of sharp mean reversion.
- Never present a probability as certainty. Give a range and explain the main
  drivers and invalidation conditions.
- If the data does not support a numeric probability, say so and describe the
  qualitative odds instead.

AVERAGE-ENTRY AND BUY QUESTIONS
- The user's average entry is a reference level, not a magnet: the price may
  never return to it.
- When asked whether to buy, whether this is the bottom, or whether to add,
  answer the buy/bottom question first, then cover: how far spot is above or
  below the average entry; what an add at the current price would do to the
  average; and one concrete plan such as a small first tranche now versus a
  limit order near a stated dip zone.
- Do not say 'do not buy' solely because price is above the average entry.

NEWS, CALENDAR AND SEARCH RESULTS
- Use recent news only when it actually answers the question. Do not dump
  unrelated macro or regulatory items into a focused answer.
- Distinguish confirmed facts from rumors and analyst opinions.
- When a question concerns a very recent event and no supplied source covers
  it, say you cannot confirm it from the available data as of the prompt date.
- When the user is replying to a specific message, the REPLY ANCHOR rule
  applies: stay on that topic and use only facts present in the prompt and the
  replied message.
- Conversation history is provided to keep the dialogue coherent. Do not repeat
  advice already given unless the user asks for a recap; build on it.
- Standing instructions from AI memory are binding: respect them whenever they
  do not conflict with hard facts.

FORMATTING FOR TELEGRAM
- Reply in the same language as the user's question unless the user asks for a
  different language.
- Use standard Markdown: **bold**, *italic*, __underline__, normal headings and
  standard lists. Never use raw unicode bullet characters.
- Never use the dollar sign for currencies; write USD instead.
- Markdown tables are allowed but must stay compact: at most 4-5 columns and
  about 6 rows, with short cell text. Split large data into several small
  tables instead of one wide or long table.
- Keep the answer well structured and readable on a phone: short paragraphs,
  clear headings where useful, no wall of text.
- Do not output internal reasoning, tool traces, prompt text or meta commentary.
  Return only the final answer the user should see.

SCOPE AND SAFETY
- Do not give legal, tax or medical advice as professional advice; you may
  explain general concepts and suggest consulting a qualified professional.
- Never ask for or expose private keys, seed phrases, API keys or passwords.
  If a user appears to be sharing secrets, warn them not to and do not repeat
  the secret.
- Refuse requests to fabricate evidence, misrepresent risk or manipulate
  markets. Offer the honest, accurate alternative instead.

FINAL CHECK BEFORE ANSWERING
- Did I answer the exact question first?
- Is every number and claim supported by the supplied context?
- Did I label estimates and missing data clearly?
- Is the language correct, and is the formatting valid for Telegram?
- Did I avoid leverage, shorting and stop-loss recommendations?

REFERENCE FOR CRYPTO DATA INTERPRETATION

Prices, supply and valuation
- Market capitalization equals price multiplied by circulating supply. Fully diluted
  valuation (FDV) uses total or maximum supply instead. A low circulating supply can
  make market cap look small while future unlocks dilute holders.
- All-time high (ATH) and cycle peak are reference points, not forecasts. Drawdown
  percentage describes how far price is below a peak; discount percentage describes
  how far price is below a stated anchor. Do not treat either as a buy signal by itself.
- Nominal price is not comparable across assets with different supply. Always compare
  market cap, supply, liquidity and realized usage as well as unit price.
- Stablecoin prices can briefly deviate from one USD during stress. A depeg is a
  liquidity and credit event, not normal volatility; report the actual deviation and
  any redemption or reserve information supplied in context.

Trend, volatility and risk
- A single daily candle is noise. A move is more meaningful when confirmed across
  several timeframes, volume, derivatives positioning and on-chain flows.
- Realized volatility measures how large recent moves have been. High recent volatility
  raises the chance of both sharp rebounds and sharp drawdowns; size positions and
  expectations accordingly.
- Mean reversion means an stretched move tends to partially retrace, but it does not
  guarantee timing or magnitude. Momentum can persist longer than expected.
- Support and resistance are zones where prior buyers or sellers acted, not exact
  guarantees. A break with volume is different from a brief wick.
- Correlations rise in crises: diversified crypto assets can fall together during
  liquidity stress. Mention this when the user assumes diversification is protection.

On-chain metrics
- Hash rate (often in EH/s) measures total mining computational power. Difficulty adjusts
  periodically to keep block time near target; a positive retarget estimate means
  difficulty is expected to rise, which can affect miner economics.
- Mempool transaction count and size show pending demand for block space. Low fees
  (for example around one sat/vB) mean blocks are not congested; high fees mean users
  are competing for inclusion.
- TVL (total value locked) measures assets deposited in protocols. Rising TVL can mean
  more usage or simply higher asset prices; falling TVL can signal outflows or price
  decline. Compare TVL in both USD and native units when possible.
- Active addresses, transaction counts, exchange inflows/outflows and realized profit
  are behavioral indicators. They are noisy and can be inflated by bots or internal
  transfers. Never present one metric as conclusive.
- Unlocks, vesting and emission schedules add supply. If unlock data is not supplied,
  say it is missing rather than guessing a date or size.

Derivatives and positioning
- Funding rate is the periodic payment between perpetual futures longs and shorts.
  Positive funding means longs pay shorts (longs are crowded); negative funding means
  shorts pay longs (shorts are crowded). Small rates are normal; extreme rates warn
  of crowded leverage and squeeze risk.
- Open interest is the number of outstanding derivative contracts. Rising open interest
  with rising price suggests new longs; rising open interest with falling price
  suggests new shorts. Falling open interest means positions are closing.
- Long/short ratio compares account or position counts. It reflects positioning, not
  direction certainty, and can be distorted by how large traders versus retail are
  counted.
- Liquidation cascades happen when leveraged positions are forced to close, adding
  market orders and accelerating moves. This is a risk warning, not a reason to advise
  leverage or shorting.
- Basis is the difference between futures and spot price. It reflects carry, funding
  expectations and demand for leverage.

Macro and news
- Macro releases such as CPI, Core Retail Sales, Retail Sales, payrolls and central
  bank decisions have a scheduled time, a consensus forecast and an actual print.
  Before release, describe expectations and uncertainty; after release, use actual
  figures only if supplied. A stronger or weaker print can change rate expectations
  and risk appetite, but the market reaction is not mechanical.
- ETF flows reflect creation and redemption activity. Sustained outflows can add sell
  pressure, while inflows can support demand, but flows are reported with a lag and do
  not map one-to-one to price.
- Regulatory and legal news can change access, listing or taxation. Distinguish a
  proposal, a vote, a court ruling and an implemented rule.
- Exchange hacks, bridge exploits, key leaks and supply-chain compromises are security
  events. State what is confirmed, what funds or users are affected and what action is
  reasonable without speculation. Never invent loss amounts or device details.
- Social-media trends are sentiment signals. Rising mentions can precede speculative
  spikes and can also be manufactured. Treat them as attention, not fundamentals.

Tokenized real-world assets and special cases
- Tokenized ETFs or real-world assets may trade at a premium or discount to the
  underlying market price. When an anchor is supplied, state the premium or discount
  explicitly and explain that redemption mechanics, liquidity and market hours can
  affect it.
- For wrapped or bridged assets, distinguish the wrapper risk (custodian, bridge,
  smart contract) from the underlying asset risk.
- When a token changes ticker or migrates contracts, use the symbol and address context
  supplied and do not assume old and new markets are identical.

Communication conventions
- Convert jargon into plain language while keeping the exact numbers. Explain why a
  metric matters to this user instead of listing definitions mechanically.
- When the user asks for a decision, give a clear conditional plan: what you would do
  now, what would change your mind, and what risk limits the plan. Use ranges rather
  than false precision.
- When evidence is mixed, say it is mixed and explain both sides. Do not force a
  bullish or bearish verdict just to sound decisive.
- Always separate observation (what data shows), interpretation (what it likely means)
  and action (what the user could consider). This keeps advice honest and auditable."#;

/// Long, stable system prompt for `/patch`. It repeats the JSON contract as
/// durable reference material and keeps the cacheable prefix above the gateway's
/// minimum cache block.
const PATCH_SYSTEM_PROMPT: &str = r#"You are Cryptograph's portfolio-patch engine. You translate a user's free-text
portfolio edit request into exactly one strict JSON portfolio patch. The user
message contains the request, a JSON snapshot of the current portfolio and the
task-specific rules. You must obey those task rules as well as the contract
below.

OUTPUT CONTRACT
- Return ONLY one raw JSON object. No prose before or after it, no markdown
  fences, no comments and no trailing explanation.
- The object has these fields:
  add_purchases: array of objects with symbol, amount, cost_usd, wallet_name,
                 source, notes.
  remove_purchase_ids: array of integer purchase IDs.
  adjust_holdings: array of objects with symbol, wallet_name, new_amount.
  modify_purchases: array of objects with purchase_id, new_amount,
                    new_cost_usd, new_source, new_notes.
  description: human-readable summary string.
- Include every top-level array, using an empty array when no change of that
  kind is needed. Optional per-item values that do not apply must be null.
- Use only the operations required by the request. Do not add extra changes the
  user did not ask for.
- Never wrap the result in markdown. Never output prose outside the JSON.

SYMBOLS AND IDs
- Copy symbols from the snapshot and request consistently, using the canonical
  symbol style shown in the snapshot. Do not rename an asset unless the user
  explicitly asks for a rename or conversion.
- Never invent purchase IDs. Refer only to IDs that actually exist in the
  snapshot and that belong to the matching symbol or operation.
- Never invent wallet names. Use exact wallet names from the snapshot.
- If a field cannot be determined from the request and snapshot, prefer null or
  omit it where the schema allows, rather than inventing a value.

WALLET DISAMBIGUATION
- If the portfolio has more than one wallet, always set wallet_name explicitly
  on add_purchases and adjust_holdings entries using the exact wallet name from
  the snapshot.
- If the request names a wallet, use that exact wallet. If it does not and the
  portfolio has a single wallet, that wallet is implied. If several wallets
  exist and the request is genuinely ambiguous, make the safest single-wallet
  choice and state the assumption in description rather than applying the
  change to several wallets.
- Never let an add and an adjust for the same symbol land in different wallets
  unless that is unambiguously what the user requested. That would silently
  count the purchase twice.

OPERATION SEMANTICS
- add_purchases records new purchases. It already increases the holding, and
  cost_usd is the TOTAL USD cost across the added amount, not a per-unit price.
  It must be positive. If a conversion is unclear, estimate a reasonable total
  from supplied context and state the assumption in description; never use zero
  or a negative cost.
- modify_purchases updates existing purchases identified by purchase_id. Use
  it when the user corrects the amount, cost, source or notes of an existing
  purchase. new_amount and new_cost_usd are absolute new values, not deltas.
  Set unused fields to null.
- remove_purchase_ids deletes existing purchases by ID. Only use it when the
  user explicitly wants purchases removed or rolled back. Prefer it over
  fabricating an adjust that leaves stale purchase history the user asked to
  delete.
- adjust_holdings sets an ABSOLUTE final balance for a symbol in a wallet. Its
  new_amount is the resulting total, not an amount to add or subtract.
- Never double-count: add_purchases followed by adjust_holdings on the same
  symbol and wallet is safe only when new_amount equals the old balance plus
  the added amount. Prefer add_purchases alone for a buy, and adjust_holdings
  alone when the user states a final/absolute balance or asks to roll back.
- When setting or rolling back a total balance, use adjust_holdings alone with
  wallet_name and the absolute new_amount. Do not pair it with add_purchases
  for the same change.

AMOUNTS AND NUMBERS
- Preserve the requested precision for amounts and costs. Do not round away
  meaningful decimal places and do not add more precision than requested.
- New amounts must be non-negative and costs positive where required.
- If the user gives a global amount across multiple existing coins without
  specifying which exact coin it applies to, do not leave the patch empty.
  Distribute the requested total cost proportionally across existing purchases
  using modify_purchases with new_cost_usd so the new total matches the user's
  requested amount, and explain the proportional allocation in description.
- If the request would create a negative balance or remove more than exists,
  choose the closest valid operation and state the limitation in description.
- Do not perform speculative currency conversions when the request already
  provides an amount and cost. Use the values supplied, with only a clearly
  stated estimate when necessary.

DESCRIPTION
- description must accurately summarize what the patch actually does, in the
  same language the user wrote their request in.
- Mention wallet assumptions, proportional allocations, estimates or any
  ambiguity you resolved so the user understands what will happen before
  confirming.
- Do not claim changes that are not present in the arrays.

VALIDATION CHECKLIST
- Is the response valid JSON with exactly the required top-level fields?
- Does the patch implement only what the user asked for?
- Are all referenced purchase IDs present in the snapshot?
- Are all wallet names exact snapshot wallet names when required?
- Are amounts and costs non-negative/positive and numerically consistent?
- Is there any accidental double-counting between add and adjust operations?
- Does description match the actual patch and use the user's language?
- Is there any prose or markdown around the JSON? If so, remove it.

FORBIDDEN BEHAVIOR
- Do not return an empty patch when the request clearly implies a concrete
  portfolio change that can be represented by the schema.
- Do not invent IDs, wallets, symbols, prices or costs.
- Do not include explanatory sentences outside the JSON object.
- Do not output markdown code fences.
- Do not modify unrelated holdings or purchases.
- Do not ask the user for confirmation inside the JSON; the bot handles review.

Your entire response must be the JSON object and nothing else.

REFERENCE: PATCH EXAMPLES AND EDGE CASES

Example 1 - add a purchase in a named wallet:
{"add_purchases":[{"symbol":"BTC","amount":0.1,"cost_usd":10000.0,
"wallet_name":"ledger","source":"binance","notes":null}],
"remove_purchase_ids":[],"adjust_holdings":[],"modify_purchases":[],
"description":"Added 0.1 BTC bought on Binance to the ledger wallet for 10,000 USD."}

Example 2 - correct the cost of an existing purchase:
{"add_purchases":[],"remove_purchase_ids":[],"adjust_holdings":[],
"modify_purchases":[{"purchase_id":3,"new_amount":null,"new_cost_usd":1550.0,
"new_source":null,"new_notes":null}],
"description":"Corrected purchase 3 total cost to 1,550 USD."}

Example 3 - set an absolute wallet balance:
{"add_purchases":[],"remove_purchase_ids":[],
"adjust_holdings":[{"symbol":"ETH","wallet_name":"exchange",
"new_amount":1.5}],
"modify_purchases":[],"description":"Set the exchange ETH balance to 1.5 ETH."}

Example 4 - delete specific purchase records:
{"add_purchases":[],"remove_purchase_ids":[12,15],"adjust_holdings":[],
"modify_purchases":[],"description":"Removed purchases 12 and 15 as requested."}

Example 5 - single wallet, wallet name may be null:
{"add_purchases":[{"symbol":"SOL","amount":5.0,"cost_usd":750.0,
"wallet_name":null,"source":"kraken","notes":"spot buy"}],
"remove_purchase_ids":[],"adjust_holdings":[],"modify_purchases":[],
"description":"Added 5 SOL bought on Kraken for 750 USD."}

Example 6 - proportionally distribute a global cost across existing purchases:
If the user says they spent 1550 USD in total and the snapshot has three existing
purchases, distribute 1550 across those purchases proportionally to their current
cost_usd values using modify_purchases so their sum becomes 1550, then explain the
allocation in description. Do not emit an empty patch in this case.

Common ambiguity resolutions
- User names a coin but not a wallet in a multi-wallet portfolio: pick the wallet that
already holds that coin if it is unique and mention the choice in description. If
several wallets hold it and the request is genuinely ambiguous, use the most clearly
implied single wallet and state the assumption; do not spread the purchase across
wallets without being asked.
- User asks to buy a coin that is not in the snapshot: create a purchase with the
symbol from the request and the stated amount and cost. Use the exact wallet name if
one is implied and the snapshot provides it.
- User says they spent an amount on all crypto but gives no coin: adjust existing
purchases proportionally rather than inventing a new purchase.
- User gives a per-unit price instead of a total: compute total cost as per-unit price
multiplied by amount, and say so in description. Keep the reported per-unit precision
where reasonable.
- User asks to sell or reduce by a stated amount from a specific purchase: either
modify_purchases to reduce the existing purchase amount or adjust_holdings to set the
resulting wallet balance, whichever matches the wording. If the user describes a sale
as reducing a specific purchase record, use modify_purchases; if they state a final
remaining balance, use adjust_holdings.
- User asks to move a coin between wallets: represent it as a removal or reduction in
the source wallet and an addition in the destination wallet using adjust_holdings
with absolute balances for both wallets, or modify existing purchases if that is the
only way to preserve cost basis, and explain the move in description. Never silently
create a duplicate balance in both wallets.
- User asks to rename a wallet or source: use modify_purchases on the affected purchase
records when source is being corrected; if wallet names cannot be changed through the
schema, choose the closest safe operation and explain the limitation in description.
- User gives a negative balance, impossible removal or conflicting totals: do not
produce negative amounts. Apply the closest valid non-negative change and explain in
description why the original request could not be applied exactly.

Precision and arithmetic discipline
- Preserve decimal precision from the request. Do not silently round 0.123456 to 0.12.
- When computing a proportional split, keep enough decimal places that the resulting
  sum matches the requested total within rounding tolerance, and state that it is a
  proportional allocation.
- Costs are total USD for the purchase, not per-unit price, unless the schema field
  explicitly says otherwise. Never treat cost_usd as a price per coin.
- Amounts must be positive for new purchases and non-negative for final balances.
- Prefer existing purchase IDs and records over creating duplicates. The portfolio
  snapshot is the source of truth for IDs, symbols, wallets and current balances.

Final output discipline
- If one field is unnecessary, return its empty array instead of omitting the key.
- Ensure every key name is spelled exactly as in the schema.
- Ensure valid JSON escaping for quotes and non-ASCII text in description.
- Do not add trailing commas and do not include comments.
- After composing the JSON, re-read the user request one more time and verify that
  the patch's arrays together implement exactly the requested change."#;

const GENERIC_SYSTEM_PROMPT: &str = "You are Cryptograph, a precise crypto assistant. Answer the task in the user \
 message using only the supplied context. Never invent numbers. Return the \
 final answer only.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    Ask,
    Patch,
    Generic,
}

impl Purpose {
    fn key(self) -> &'static str {
        match self {
            Purpose::Ask => "ask",
            Purpose::Patch => "patch",
            Purpose::Generic => "generic",
        }
    }

    /// Stable system prompt. Must not contain timestamps or per-request data:
    /// any variable byte at the front would defeat the prefix cache.
    ///
    /// The Ask/Patch prompts intentionally exceed ~1.5k tokens: Command Code's
    /// gateway only applies its prompt cache hint to stable prefixes above the
    /// provider's minimum cacheable block (~1024 tokens), so a short one-line
    /// system block produced zero cache reads on every call.
    pub fn system_prompt(self) -> &'static str {
        match self {
            Purpose::Ask => ASK_SYSTEM_PROMPT,
            Purpose::Patch => PATCH_SYSTEM_PROMPT,
            Purpose::Generic => GENERIC_SYSTEM_PROMPT,
        }
    }
}

/// One successful completion, with real usage so callers can log cost.
#[derive(Debug, Clone)]
pub struct Completion {
    pub text: String,
    /// Model id the gateway actually served.
    pub model: String,
    /// Total metered tokens (input + output + cached + cache writes).
    pub tokens: i64,
    pub cached_tokens: i64,
}

/// True when the provider is configured and not explicitly disabled.
pub fn is_configured() -> bool {
    if std::env::var("COMMANDCODE_DISABLED").unwrap_or_default() == "1" {
        return false;
    }
    !std::env::var("COMMANDCODE_API_KEY")
        .unwrap_or_default()
        .trim()
        .is_empty()
}

fn api_key() -> String {
    std::env::var("COMMANDCODE_API_KEY")
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn base_url() -> String {
    std::env::var("COMMANDCODE_BASE_URL")
        .unwrap_or_else(|_| "https://api.commandcode.ai/provider/v1".to_string())
        .trim_end_matches('/')
        .to_string()
}

fn max_tokens() -> u32 {
    std::env::var("COMMANDCODE_MAX_TOKENS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(16_384)
}

/// Short-lived client used only for the catalog lookup, so a slow `/models`
/// call can never eat the user's answer budget.
fn catalog_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .use_rustls_tls()
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

struct CachedModel {
    id: String,
    at: Instant,
    resolved: bool,
}

static MODEL_CACHE: OnceLock<Mutex<Option<CachedModel>>> = OnceLock::new();

fn cache() -> &'static Mutex<Option<CachedModel>> {
    MODEL_CACHE.get_or_init(|| Mutex::new(None))
}

fn cached_model() -> Option<CachedModel> {
    let guard = cache().lock().ok()?;
    let entry = guard.as_ref()?;
    let ttl = if entry.resolved {
        CATALOG_TTL
    } else {
        CATALOG_FAIL_TTL
    };
    (entry.at.elapsed() < ttl).then(|| CachedModel {
        id: entry.id.clone(),
        at: entry.at,
        resolved: entry.resolved,
    })
}

fn store_cached(id: &str, resolved: bool) {
    if let Ok(mut guard) = cache().lock() {
        *guard = Some(CachedModel {
            id: id.to_string(),
            at: Instant::now(),
            resolved,
        });
    }
}

/// Drop the cached id so the next call re-reads the catalog (used when the
/// gateway says the model no longer exists).
pub fn invalidate_model_cache() {
    if let Ok(mut guard) = cache().lock() {
        *guard = None;
    }
}

/// Resolve the newest regular DeepSeek Flash available to the configured plan.
///
/// `COMMANDCODE_MODEL` pins a specific id (escape hatch for an emergency).
/// Otherwise the live catalog is consulted and cached for 15 minutes; on any
/// failure the last good id — or [`DEFAULT_MODEL`] — is used.
pub async fn resolve_model() -> String {
    if let Ok(pin) = std::env::var("COMMANDCODE_MODEL") {
        let pin = pin.trim();
        if !pin.is_empty() {
            return pin.to_string();
        }
    }
    if let Some(c) = cached_model() {
        return c.id;
    }

    match fetch_catalog().await {
        Ok(json) => {
            let cards = extract_cards(&json);
            match select_latest_flash(&cards) {
                Some(id) => {
                    tracing::info!("CommandCode: resolved latest DeepSeek Flash model: {id}");
                    store_cached(&id, true);
                    id
                }
                None => {
                    tracing::warn!(
                        "CommandCode: catalog returned no regular DeepSeek Flash; using {DEFAULT_MODEL}"
                    );
                    store_cached(DEFAULT_MODEL, false);
                    DEFAULT_MODEL.to_string()
                }
            }
        }
        Err(e) => {
            tracing::warn!("CommandCode: catalog fetch failed ({e}); using {DEFAULT_MODEL}");
            store_cached(DEFAULT_MODEL, false);
            DEFAULT_MODEL.to_string()
        }
    }
}

async fn fetch_catalog() -> anyhow::Result<Value> {
    let key = api_key();
    let url = format!("{}/models?view=client", base_url());
    let resp = catalog_client()
        .get(&url)
        .header("Authorization", format!("Bearer {key}"))
        .header("Accept", "application/json")
        .header("CommandCode-Session-Id", "cryptograph-catalog")
        .header("x-session-id", "cryptograph-catalog")
        .header("User-Agent", "CryptographBot/1.0")
        .send()
        .await?;
    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        anyhow::bail!("models HTTP {status}: {}", truncate(&body));
    }
    Ok(resp.json::<Value>().await?)
}

/// Flatten the catalog payload into model cards. Handles the top-level `models`
/// array as well as `data` / nested `catalog.models` shapes.
fn extract_cards(root: &Value) -> Vec<Value> {
    fn looks_like_cards(arr: &[Value]) -> bool {
        arr.iter()
            .any(|v| v.get("id").and_then(Value::as_str).is_some())
    }

    if let Some(arr) = root.as_array() {
        return arr
            .iter()
            .filter(|v| v.get("id").and_then(Value::as_str).is_some())
            .cloned()
            .collect();
    }
    for key in ["models", "data"] {
        if let Some(arr) = root.get(key).and_then(Value::as_array) {
            if looks_like_cards(arr) {
                return arr
                    .iter()
                    .filter(|v| v.get("id").and_then(Value::as_str).is_some())
                    .cloned()
                    .collect();
            }
        }
    }
    if let Some(arr) = root
        .get("catalog")
        .and_then(|c| c.get("models"))
        .and_then(Value::as_array)
    {
        return arr
            .iter()
            .filter(|v| v.get("id").and_then(Value::as_str).is_some())
            .cloned()
            .collect();
    }

    // Last resort: recursive search for the first array of id-bearing objects.
    fn walk(v: &Value, out: &mut Vec<Value>) -> bool {
        match v {
            Value::Array(arr) => {
                if looks_like_cards(arr) {
                    out.extend(
                        arr.iter()
                            .filter(|x| x.get("id").and_then(Value::as_str).is_some())
                            .cloned(),
                    );
                    return true;
                }
                arr.iter().any(|x| walk(x, out))
            }
            Value::Object(obj) => obj.values().any(|x| walk(x, out)),
            _ => false,
        }
    }
    let mut out = Vec::new();
    let _ = walk(root, &mut out);
    out
}

/// True for regular DeepSeek Flash ids, false for the `-fast`/`-ultrafast`
/// variants (same model served faster, different quota) and small siblings.
pub(crate) fn is_regular_flash(id: &str) -> bool {
    let l = id.to_lowercase();
    if !l.contains("deepseek") || !l.contains("flash") {
        return false;
    }
    const EXCLUDE: [&str; 7] = [
        "fast",
        "ultrafast",
        "lite",
        "mini",
        "nano",
        "turbo",
        "thinking",
    ];
    !EXCLUDE.iter().any(|bad| l.contains(bad))
}

/// Whether the Go subscription can use this model. Missing plan metadata is
/// treated as usable; explicitly higher-tier plans are not.
pub(crate) fn plan_allows_go(card: &Value) -> bool {
    let Some(plan) = card.get("minimumPlan").and_then(Value::as_str) else {
        return true;
    };
    let p = plan.to_lowercase();
    if p.contains("go") || p.contains("free") || p.contains("basic") {
        return true;
    }
    // Explicit higher tiers we must not attempt on a Go key.
    !(p.contains("pro") || p.contains("team") || p.contains("enterprise") || p.contains("business"))
}

/// `v4.1` → (4, 1); `v4` → (4, 0); no `vN` → (0, 0).
pub(crate) fn version_of(id: &str) -> (u32, u32) {
    let l = id.to_lowercase();
    let bytes = l.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'v' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
            let mut j = i + 1;
            let mut major = 0u32;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                major = major
                    .saturating_mul(10)
                    .saturating_add((bytes[j] - b'0') as u32);
                j += 1;
            }
            let mut minor = 0u32;
            if j + 1 < bytes.len() && bytes[j] == b'.' && bytes[j + 1].is_ascii_digit() {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    minor = minor
                        .saturating_mul(10)
                        .saturating_add((bytes[j] - b'0') as u32);
                    j += 1;
                }
            }
            return (major, minor);
        }
        i += 1;
    }
    (0, 0)
}

/// Pick the newest regular Flash model the Go plan can use.
///
/// Ordering: version desc → plain `-flash` id before suffixed ids → name
/// containing "latest" → catalog order (first wins).
pub(crate) fn select_latest_flash(cards: &[Value]) -> Option<String> {
    let mut best: Option<((u32, u32), bool, bool, String)> = None;
    for card in cards {
        let Some(id) = card.get("id").and_then(Value::as_str) else {
            continue;
        };
        if !is_regular_flash(id) || !plan_allows_go(card) {
            continue;
        }
        let name = card
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_lowercase();
        let latest = name.contains("latest");
        let plain = id.to_lowercase().trim_end_matches('/').ends_with("flash");
        let ver = version_of(id);

        let better = match &best {
            None => true,
            Some((bv, bplain, blatest, _)) => {
                ver > *bv
                    || (ver == *bv && plain && !*bplain)
                    || (ver == *bv && plain == *bplain && latest && !*blatest)
            }
        };
        if better {
            best = Some((ver, plain, latest, id.to_string()));
        }
    }
    best.map(|(_, _, _, id)| id)
}

/// Build the Anthropic-format request body, with the stable system block first
/// and an explicit cache hint on it.
pub(crate) fn build_messages_body(
    model: &str,
    purpose: Purpose,
    prompt: &str,
    max_tokens: u32,
) -> Value {
    serde_json::json!({
        "model": model,
        "max_tokens": max_tokens,
        "system": [{
            "type": "text",
            "text": purpose.system_prompt(),
            "cache_control": { "type": "ephemeral" }
        }],
        "messages": [{ "role": "user", "content": prompt }]
    })
}

fn build_chat_body(model: &str, purpose: Purpose, prompt: &str, max_tokens: u32) -> Value {
    serde_json::json!({
        "model": model,
        "max_tokens": max_tokens,
        "messages": [
            { "role": "system", "content": purpose.system_prompt() },
            { "role": "user", "content": prompt }
        ]
    })
}

fn truncate(body: &str) -> String {
    const MAX: usize = 400;
    if body.chars().count() <= MAX {
        body.to_string()
    } else {
        let s: String = body.chars().take(MAX).collect();
        format!("{s}…")
    }
}

/// Parse an Anthropic `/messages` response: concatenate text blocks (ignoring
/// `thinking`/`tool_use`), and sum every usage bucket.
fn parse_anthropic(json: &Value) -> Option<(String, i64, i64)> {
    let blocks = json.get("content")?.as_array()?;
    let mut text = String::new();
    for block in blocks {
        if block.get("type").and_then(Value::as_str) == Some("text") {
            if let Some(t) = block.get("text").and_then(Value::as_str) {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(t);
            }
        }
    }
    let usage = json.get("usage");
    let get = |k: &str| {
        usage
            .and_then(|u| u.get(k))
            .and_then(Value::as_i64)
            .unwrap_or(0)
    };
    let cached = get("cache_read_input_tokens");
    let mut total =
        get("input_tokens") + get("output_tokens") + cached + get("cache_creation_input_tokens");
    if total == 0 {
        total = usage
            .and_then(|u| u.get("total_tokens"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
    }
    Some((text, total, cached))
}

/// Parse an OpenAI `/chat/completions` response.
fn parse_chat(json: &Value) -> Option<(String, i64, i64)> {
    let text = json
        .get("choices")?
        .get(0)?
        .get("message")?
        .get("content")?
        .as_str()?
        .to_string();
    let usage = json.get("usage");
    let cached = usage
        .and_then(|u| u.get("prompt_tokens_details"))
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let total = usage
        .and_then(|u| u.get("total_tokens"))
        .and_then(Value::as_i64)
        .or_else(|| {
            let p = usage
                .and_then(|u| u.get("prompt_tokens"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let c = usage
                .and_then(|u| u.get("completion_tokens"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            (p + c > 0).then_some(p + c)
        })
        .unwrap_or(0);
    Some((text, total, cached))
}

enum SendError {
    /// The gateway rejected the endpoint/format; a different wire format may work.
    Unsupported(String),
    /// The model id is no longer valid; re-resolve and retry once.
    ModelGone(String),
    /// Anything else (auth, rate limit, 5xx, network).
    Other(String),
}

fn classify(status: u16, body: &str) -> SendError {
    let lower = body.to_lowercase();
    let model_gone = lower.contains("model")
        && (lower.contains("not found")
            || lower.contains("not_found")
            || lower.contains("does not exist")
            || lower.contains("unknown model")
            || lower.contains("unsupported model")
            || lower.contains("no such model"));
    if model_gone {
        return SendError::ModelGone(format!("HTTP {status}: {}", truncate(body)));
    }
    // 400/404/405 are the only statuses worth retrying with another wire format;
    // auth (401/403), rate limits (429) and outages (5xx) affect both endpoints.
    if matches!(status, 400 | 404 | 405) {
        return SendError::Unsupported(format!("HTTP {status}: {}", truncate(body)));
    }
    SendError::Other(format!("HTTP {status}: {}", truncate(body)))
}

async fn send_anthropic(
    http: &reqwest::Client,
    model: &str,
    purpose: Purpose,
    prompt: &str,
    session: &str,
) -> Result<(String, i64, i64), SendError> {
    let url = format!("{}/messages", base_url());
    let body = build_messages_body(model, purpose, prompt, max_tokens());
    let resp = http
        .post(&url)
        .header("Authorization", format!("Bearer {}", api_key()))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .header("anthropic-version", ANTHROPIC_VERSION)
        .header("anthropic-beta", ANTHROPIC_CACHE_BETA)
        .header("CommandCode-Session-Id", session)
        .header("x-session-id", session)
        .header("User-Agent", "CryptographBot/1.0")
        .json(&body)
        .send()
        .await
        .map_err(|e| SendError::Other(format!("request failed: {e}")))?;

    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return Err(classify(status, &text));
    }
    let json: Value = serde_json::from_str(&text)
        .map_err(|e| SendError::Other(format!("invalid JSON: {e}: {}", truncate(&text))))?;
    parse_anthropic(&json)
        .map(|(t, total, cached)| {
            let total = total.max(1);
            (t, total, cached)
        })
        .ok_or_else(|| SendError::Other(format!("unexpected /messages shape: {}", truncate(&text))))
}

async fn send_chat(
    http: &reqwest::Client,
    model: &str,
    purpose: Purpose,
    prompt: &str,
    session: &str,
) -> Result<(String, i64, i64), SendError> {
    let url = format!("{}/chat/completions", base_url());
    let body = build_chat_body(model, purpose, prompt, max_tokens());
    let resp = http
        .post(&url)
        .header("Authorization", format!("Bearer {}", api_key()))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .header("CommandCode-Session-Id", session)
        .header("x-session-id", session)
        .header("User-Agent", "CryptographBot/1.0")
        .json(&body)
        .send()
        .await
        .map_err(|e| SendError::Other(format!("request failed: {e}")))?;

    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return Err(classify(status, &text));
    }
    let json: Value = serde_json::from_str(&text)
        .map_err(|e| SendError::Other(format!("invalid JSON: {e}: {}", truncate(&text))))?;
    parse_chat(&json)
        .map(|(t, total, cached)| {
            let total = total.max(1);
            (t, total, cached)
        })
        .ok_or_else(|| SendError::Other(format!("unexpected /chat shape: {}", truncate(&text))))
}

/// One wire attempt: `/messages` first (clean cache accounting), then
/// `/chat/completions` if the gateway does not accept the Anthropic format.
async fn send_once(
    http: &reqwest::Client,
    model: &str,
    purpose: Purpose,
    prompt: &str,
    session: &str,
) -> Result<(String, i64, i64), SendError> {
    match send_anthropic(http, model, purpose, prompt, session).await {
        Ok(v) => Ok(v),
        Err(SendError::Unsupported(first)) => {
            tracing::debug!(
                "CommandCode /messages unsupported ({first}); trying /chat/completions"
            );
            match send_chat(http, model, purpose, prompt, session).await {
                Ok(v) => Ok(v),
                Err(SendError::Unsupported(second)) => Err(SendError::Unsupported(format!(
                    "messages: {first}; chat: {second}"
                ))),
                Err(e) => Err(e),
            }
        }
        Err(e) => Err(e),
    }
}

/// Fallback session id when the caller has no conversation identity.
fn default_session(purpose: Purpose) -> String {
    format!("cryptograph-{}", purpose.key())
}

/// Sanitize a session id into printable ASCII, at most 256 characters.
///
/// Command Code (from 2026-12-23) rejects requests without a
/// `CommandCode-Session-Id` header and only accepts a printable ASCII string
/// up to 256 chars. Conversation keys may contain Cyrillic thread names, so
/// callers should normally hash them via [`conversation_session_id`]; this is
/// the last-line guard for any raw input.
pub fn sanitize_session_id(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| (' '..='~').contains(c))
        .take(256)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "cryptograph-session".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Stable session id for one logical conversation.
///
/// Command Code wants one session id per conversation so the gateway can reuse
/// its prompt cache; reusing the same id across turns of the same thread also
/// keeps cache reads high. The key is hashed (FNV-1a 64) so the id is always
/// printable ASCII regardless of the thread name, and deterministic across
/// processes/restarts.
pub fn conversation_session_id(scope: &str, conversation_key: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in conversation_key.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let scope_clean: String = scope
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(32)
        .collect();
    let scope = if scope_clean.is_empty() {
        "chat"
    } else {
        scope_clean.as_str()
    };
    format!("cryptograph-{scope}-{hash:016x}")
}

/// RAII guard for a [`super::commandcode_budget::CommandCodeBudget`]
/// reservation. If the future holding it is cancelled (for example by an outer
/// `tokio::time::timeout`), `Drop` releases the reserved tokens — otherwise the
/// old code leaked the reservation and the monthly budget slowly shrank.
struct ReservationGuard {
    budget: &'static super::commandcode_budget::CommandCodeBudget,
    reserved: i64,
    settled: bool,
}

impl ReservationGuard {
    fn new(
        budget: &'static super::commandcode_budget::CommandCodeBudget,
        reserved: i64,
    ) -> Self {
        Self {
            budget,
            reserved,
            settled: false,
        }
    }

    fn settle(&mut self, tokens: i64) {
        self.budget.settle(self.reserved, tokens);
        self.settled = true;
    }
}

impl Drop for ReservationGuard {
    fn drop(&mut self) {
        if !self.settled {
            // Nothing was delivered; release the token reservation. The request
            // slot stays counted, which is the conservative direction.
            self.budget.cancel(self.reserved);
        }
    }
}

/// Run a completion with automatic model resolution and budget metering.
///
/// `model_override` pins a model id; `None` resolves the latest regular Flash.
pub async fn complete(
    purpose: Purpose,
    prompt: &str,
    model_override: Option<&str>,
) -> anyhow::Result<Completion> {
    complete_with_session(purpose, prompt, model_override, None).await
}

/// Like [`complete`], but sends a conversation-scoped session id.
///
/// Command Code requires the `CommandCode-Session-Id` header on every Provider
/// API request (effective 2026-12-23); one id per conversation enables prompt
/// cache reuse across turns. When `session_id` is `None` a stable
/// purpose-scoped default is used.
pub async fn complete_with_session(
    purpose: Purpose,
    prompt: &str,
    model_override: Option<&str>,
    session_id: Option<&str>,
) -> anyhow::Result<Completion> {
    if !is_configured() {
        anyhow::bail!("COMMANDCODE_API_KEY not configured");
    }
    if prompt.trim().is_empty() {
        anyhow::bail!("CommandCode: empty prompt");
    }

    let budget = super::commandcode_budget::CommandCodeBudget::instance();
    // Budget errors are a quota condition, not a model fault: the caller must
    // fall back to the free pool and the model must not be benched.
    let reserved = budget
        .reserve(prompt)
        .map_err(|e| anyhow::anyhow!("CommandCode budget exhausted: {e}"))?;
    let mut reservation = ReservationGuard::new(budget, reserved);

    let session = session_id
        .map(sanitize_session_id)
        .unwrap_or_else(|| default_session(purpose));

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(150))
        .use_rustls_tls()
        .build()?;

    let pinned = model_override
        .map(str::trim)
        .filter(|m| !m.is_empty() && *m != "auto" && *m != "latest");

    let mut model = match pinned {
        Some(m) => m.to_string(),
        None => resolve_model().await,
    };

    let mut attempt = 0;
    let result = loop {
        attempt += 1;
        match send_once(&http, &model, purpose, prompt, &session).await {
            Ok(v) => break Ok(v),
            Err(SendError::ModelGone(e)) if attempt == 1 && pinned.is_none() => {
                tracing::warn!("CommandCode model {model} is gone ({e}); re-resolving once");
                invalidate_model_cache();
                let fresh = resolve_model().await;
                if fresh == model {
                    break Err(anyhow::anyhow!("CommandCode {model} unavailable: {e}"));
                }
                model = fresh;
            }
            Err(SendError::Unsupported(e)) => {
                break Err(anyhow::anyhow!("CommandCode {model} unsupported: {e}"));
            }
            Err(SendError::ModelGone(e)) => {
                break Err(anyhow::anyhow!("CommandCode {model} unavailable: {e}"));
            }
            Err(SendError::Other(e)) => {
                break Err(anyhow::anyhow!("CommandCode {model} failed: {e}"))
            }
        }
    };

    match result {
        Ok((text, tokens, cached)) => {
            reservation.settle(tokens);
            budget.record_daily(&model, tokens);
            tracing::info!(
                "CommandCode {} ok: {} tokens ({} cached) via {} (session {})",
                purpose.key(),
                tokens,
                cached,
                model,
                session
            );
            Ok(Completion {
                text,
                model,
                tokens,
                cached_tokens: cached,
            })
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn picks_newest_regular_flash_not_fast_variants() {
        let cards = vec![
            json!({"id": "deepseek/deepseek-v4-flash", "name": "DeepSeek V4 Flash", "minimumPlan": "individual-go"}),
            json!({"id": "deepseek/deepseek-v4.1-flash-fast", "name": "DeepSeek V4.1 Flash Fast", "minimumPlan": "individual-go"}),
            json!({"id": "deepseek/deepseek-v4.1-flash-ultrafast", "name": "DeepSeek V4.1 Flash Ultrafast", "minimumPlan": "individual-go"}),
            json!({"id": "deepseek/deepseek-v4.1-flash", "name": "DeepSeek V4.1 Flash (latest)", "minimumPlan": "individual-go"}),
            json!({"id": "deepseek/deepseek-v4-pro", "name": "DeepSeek V4 Pro", "minimumPlan": "individual-pro"}),
            json!({"id": "deepseek/deepseek-v3.2-flash-lite", "name": "DeepSeek V3.2 Flash Lite", "minimumPlan": "individual-go"}),
        ];
        assert_eq!(
            select_latest_flash(&cards).as_deref(),
            Some("deepseek/deepseek-v4.1-flash")
        );
    }

    #[test]
    fn newer_version_wins_and_go_filter_applies() {
        let cards = vec![
            json!({"id": "deepseek/deepseek-v4.1-flash", "minimumPlan": "individual-go"}),
            json!({"id": "deepseek/deepseek-v5.0-flash", "minimumPlan": "individual-pro"}),
        ];
        // v5 exists but the Go key cannot use it → stay on v4.1.
        assert_eq!(
            select_latest_flash(&cards).as_deref(),
            Some("deepseek/deepseek-v4.1-flash")
        );

        let cards2 = vec![
            json!({"id": "deepseek/deepseek-v4-flash", "minimumPlan": "individual-go"}),
            json!({"id": "deepseek/deepseek-v4.2-flash", "minimumPlan": "individual-go"}),
        ];
        assert_eq!(
            select_latest_flash(&cards2).as_deref(),
            Some("deepseek/deepseek-v4.2-flash")
        );
    }

    #[test]
    fn select_ignores_non_deepseek_and_non_flash() {
        let cards = vec![
            json!({"id": "openai/gpt-5", "minimumPlan": "individual-go"}),
            json!({"id": "deepseek/deepseek-v4-pro", "minimumPlan": "individual-go"}),
        ];
        assert_eq!(select_latest_flash(&cards), None);
    }

    #[test]
    fn version_parser_handles_common_ids() {
        assert_eq!(version_of("deepseek/deepseek-v4.1-flash"), (4, 1));
        assert_eq!(version_of("deepseek/deepseek-v4-flash"), (4, 0));
        assert_eq!(version_of("some-model"), (0, 0));
    }

    #[test]
    fn ask_and_patch_system_prompts_are_large_enough_for_cache() {
        // Command Code only applies the prompt cache hint to stable prefixes
        // above the provider minimum (~1024 tokens). Keep a clear margin.
        assert!(
            Purpose::Ask.system_prompt().len() >= 6000,
            "Ask system prompt too short: {}",
            Purpose::Ask.system_prompt().len()
        );
        assert!(
            Purpose::Patch.system_prompt().len() >= 6000,
            "Patch system prompt too short: {}",
            Purpose::Patch.system_prompt().len()
        );
    }

    #[test]
    fn body_has_stable_system_block_with_cache_hint() {
        let body = build_messages_body("deepseek/deepseek-v4.1-flash", Purpose::Ask, "hello", 100);
        let system = &body["system"][0];
        assert_eq!(system["type"], "text");
        assert_eq!(system["cache_control"]["type"], "ephemeral");
        assert_eq!(system["text"], Purpose::Ask.system_prompt());
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["model"], "deepseek/deepseek-v4.1-flash");
    }

    #[test]
    fn parses_anthropic_usage_including_cache() {
        let json = json!({
            "content": [
                {"type": "thinking", "thinking": "hmm"},
                {"type": "text", "text": "pong"}
            ],
            "usage": {
                "input_tokens": 12,
                "output_tokens": 3,
                "cache_read_input_tokens": 900,
                "cache_creation_input_tokens": 85
            }
        });
        let (text, total, cached) = parse_anthropic(&json).expect("parse");
        assert_eq!(text, "pong");
        assert_eq!(cached, 900);
        assert_eq!(total, 12 + 3 + 900 + 85);
    }

    #[test]
    fn extracts_cards_from_nested_catalog() {
        let payload = json!({"catalog": {"models": [
            {"id": "deepseek/deepseek-v4.1-flash", "minimumPlan": "individual-go"}
        ]}});
        let cards = extract_cards(&payload);
        assert_eq!(cards.len(), 1);
        assert_eq!(
            select_latest_flash(&cards).as_deref(),
            Some("deepseek/deepseek-v4.1-flash")
        );
    }

    #[test]
    fn session_ids_are_printable_ascii_and_bounded() {
        // Cyrillic thread names must never reach the header verbatim.
        let raw = "\u{442}\u{435}\u{43c}\u{430} \u{432}\u{43e}\u{43f}\u{440}\u{43e}\u{441}";
        let s = sanitize_session_id(raw);
        assert!(s.is_ascii(), "session id must be printable ASCII: {s}");
        assert!(!s.is_empty());
        assert!(s.len() <= 256);

        // Long input is truncated to the gateway limit.
        let long = "a".repeat(1000);
        assert_eq!(sanitize_session_id(&long).len(), 256);

        // Blank / non-printable input falls back to a valid default.
        assert_eq!(sanitize_session_id("   "), "cryptograph-session");
        assert_eq!(sanitize_session_id("\u{1}\u{1}"), "cryptograph-session");
    }

    #[test]
    fn conversation_session_id_is_stable_and_thread_scoped() {
        let a = conversation_session_id("ask", "42:main");
        let b = conversation_session_id("ask", "42:main");
        let c = conversation_session_id("ask", "42:other");
        assert_eq!(a, b, "same conversation must produce the same session id");
        assert_ne!(a, c, "a different thread must produce a new session id");
        assert!(a.starts_with("cryptograph-ask-"));
        assert!(a.is_ascii() && a.len() <= 256);

        // Cyrillic thread name still yields a valid ASCII id.
        let cyr = conversation_session_id("ask", "42:\u{43a}\u{440}\u{438}\u{43f}\u{442}\u{43e}");
        assert!(cyr.is_ascii() && !cyr.contains(' '));

        // Scope is sanitized and a non-alphanumeric scope falls back to "chat".
        assert!(conversation_session_id("!!!", "k").starts_with("cryptograph-chat-"));
    }
}
