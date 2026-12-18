use dashmap::DashMap;
use std::collections::HashSet;
use std::sync::Arc;
use teloxide::{prelude::*, types::ParseMode};

use crate::{
    bot::keyboards,
    config::Config,
    crypto::{
        ai::prompts::{build_patch_critic_prompt, build_patch_generator_prompt},
        CryptoClient,
    },
    db::Store,
    format::fmt_usd_signed,
    models::{
        HoldingAdjust, NewPurchase, PaidCurrency, PendingPatch, Portfolio, PortfolioPatch,
        Purchase, WalletKind,
    },
};

/// In-memory store for pending patches awaiting user approval.
/// Key = token (hex-encoded random 8 bytes), Value = PendingPatch.
pub type PatchStore = Arc<DashMap<String, PendingPatch>>;

pub fn new_patch_store() -> PatchStore {
    Arc::new(DashMap::new())
}

/// Drop every pending patch belonging to `user_id`. Called right before a newer
/// preview is stored, so a user only ever has one confirmable patch and an
/// obsolete "Apply" button cannot mutate a portfolio that already moved on.
pub fn invalidate_pending_for_user(patch_store: &PatchStore, user_id: u64) {
    patch_store.retain(|_, p| p.user_id != user_id);
}

async fn call_fallback_models(
    client: &reqwest::Client,
    config: &Config,
    prompt: &str,
    preferred_model: Option<&str>,
    session_id: &str,
) -> anyhow::Result<String> {
    use crate::crypto::ai::providers::call_any_model;

    // Manual /patch always tries Command Code DeepSeek Flash first, then falls
    // back to the existing preferred + pool models on any failure.
    if crate::crypto::ai::commandcode::is_configured() {
        match tokio::time::timeout(
            std::time::Duration::from_secs(90),
            crate::crypto::ai::commandcode::complete_with_session(
                crate::crypto::ai::commandcode::Purpose::Patch,
                prompt,
                None,
                Some(session_id),
            ),
        )
        .await
        {
            Ok(Ok(comp)) if !comp.text.trim().is_empty() => {
                tracing::info!(
                    "Patch: CommandCode answered via {} ({} tokens, {} cached)",
                    comp.model,
                    comp.tokens,
                    comp.cached_tokens
                );
                return Ok(comp.text.trim().to_string());
            }
            Ok(Err(e)) => tracing::warn!(
                "Patch: CommandCode failed ({}); falling back to pool",
                crate::format::redact_secrets(&e.to_string())
            ),
            Err(_) => tracing::warn!("Patch: CommandCode timed out; falling back to pool"),
            _ => {}
        }
    }

    let mut candidates = Vec::new();
    if let Some(pref) = preferred_model {
        candidates.push(pref.to_string());
    }

    let default_candidates = crate::crypto::ai::pools::get_available_models(Some("main"));

    for c in default_candidates {
        if !candidates.contains(&c) {
            candidates.push(c);
        }
    }

    let mut last_err = anyhow::anyhow!("No AI models configured or reachable");
    for model_id in candidates {
        tracing::info!("Trying AI model: {}", model_id);
        match call_any_model(client, &config.gemini_api_key, &model_id, prompt, None).await {
            Ok(res) if res.trim().is_empty() => {
                // Some providers return an empty completion instead of an error.
                // Treat it as a failed attempt and try the next model instead of
                // handing "" to the JSON parser (which produced the confusing
                // "model occasionally returns an empty answer" reply).
                tracing::warn!(
                    "AI model {} returned an empty answer; trying next",
                    model_id
                );
                last_err = anyhow::anyhow!("model {model_id} returned an empty answer");
            }
            Ok(res) => {
                tracing::info!("AI model {} succeeded!", model_id);
                return Ok(res);
            }
            Err(e) => {
                tracing::warn!("AI model {} failed: {}", model_id, e);
                last_err = e;
            }
        }
    }
    Err(last_err)
}

fn generate_token() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// Builds a compact JSON snapshot of the portfolio for the AI to parse.
fn build_portfolio_snapshot(portfolio: &Portfolio) -> String {
    let purchases: Vec<serde_json::Value> = portfolio
        .purchases
        .iter()
        .map(|p| {
            serde_json::json!({
                "id": p.id,
                "symbol": p.symbol,
                "amount": p.amount,
                "cost_usd": p.cost_usd,
                "source": p.source,
                "notes": p.notes,
            })
        })
        .collect();

    let holdings: Vec<serde_json::Value> = portfolio
        .holdings
        .iter()
        .map(|h| {
            let wallet_name = portfolio
                .wallets
                .iter()
                .find(|w| w.id == h.wallet_id)
                .map(|w| w.name.clone())
                .unwrap_or_else(|| format!("wallet#{}", h.wallet_id));
            serde_json::json!({
                "symbol": h.symbol,
                "amount": h.amount,
                "wallet": wallet_name,
                "wallet_id": h.wallet_id,
            })
        })
        .collect();

    let wallets: Vec<serde_json::Value> = portfolio
        .wallets
        .iter()
        .map(|w| {
            serde_json::json!({
                "id": w.id,
                "name": w.name,
                "kind": format!("{:?}", w.kind),
            })
        })
        .collect();

    serde_json::json!({
        "purchases": purchases,
        "holdings": holdings,
        "wallets": wallets,
    })
    .to_string()
}

/// Formats a patch into a human-readable Telegram HTML summary.
fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Treat empty/placeholder wallet names emitted by the model as absent.
fn clean_wallet_name(name: Option<&str>) -> Option<&str> {
    let trimmed = name?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "?" | "unknown" | "null" | "none" | "n/a" | "-" | "—"
    ) {
        return None;
    }
    Some(trimmed)
}

/// Finds a wallet by its label or exchange name (case-insensitive). Exchange
/// matching only succeeds when unambiguous, because several wallets can live
/// on the same exchange.
fn find_wallet_id_by_name(portfolio: &Portfolio, name: &str) -> Option<u64> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    if let Some(w) = portfolio
        .wallets
        .iter()
        .find(|w| w.name.eq_ignore_ascii_case(name))
    {
        return Some(w.id);
    }
    let mut matches = portfolio.wallets.iter().filter(|w| {
        w.exchange
            .as_deref()
            .map(|e| e.eq_ignore_ascii_case(name))
            .unwrap_or(false)
    });
    let first = matches.next()?;
    if matches.next().is_none() {
        Some(first.id)
    } else {
        None
    }
}

fn find_explicit_wallet_id(portfolio: &Portfolio, name: Option<&str>) -> Option<u64> {
    find_wallet_id_by_name(portfolio, clean_wallet_name(name)?)
}

fn unique_id(ids: impl Iterator<Item = u64>) -> Option<u64> {
    let mut iter = ids;
    let first = iter.next()?;
    if iter.all(|id| id == first) {
        Some(first)
    } else {
        None
    }
}

fn unique_wallet_id_by_kind(portfolio: &Portfolio, kind: WalletKind) -> Option<u64> {
    unique_id(
        portfolio
            .wallets
            .iter()
            .filter(|w| w.kind == kind)
            .map(|w| w.id),
    )
}

/// Infers a wallet from the purchase `source` (e.g. "Binance" or "Exchange").
/// Only returns a wallet when the match is unique.
fn find_wallet_id_from_source(portfolio: &Portfolio, source: Option<&str>) -> Option<u64> {
    let source = source?.trim();
    if source.is_empty() {
        return None;
    }
    let lower = source.to_ascii_lowercase();
    if matches!(lower.as_str(), "?" | "unknown" | "null" | "none" | "n/a") {
        return None;
    }
    if let Some(id) = find_wallet_id_by_name(portfolio, source) {
        return Some(id);
    }

    let mut substring_ids = Vec::new();
    for w in &portfolio.wallets {
        let name_hit = !w.name.trim().is_empty() && lower.contains(&w.name.to_lowercase());
        let exchange_hit = w
            .exchange
            .as_deref()
            .map(|e| !e.trim().is_empty() && lower.contains(&e.to_lowercase()))
            .unwrap_or(false);
        if (name_hit || exchange_hit) && !substring_ids.contains(&w.id) {
            substring_ids.push(w.id);
        }
    }
    if substring_ids.len() == 1 {
        return Some(substring_ids[0]);
    }

    if lower.contains("exchange") || lower.contains("бирж") {
        return unique_wallet_id_by_kind(portfolio, WalletKind::Exchange);
    }
    if lower.contains("cold") || lower.contains("ledger") {
        return unique_wallet_id_by_kind(portfolio, WalletKind::Cold);
    }
    if lower.contains("hot") {
        return unique_wallet_id_by_kind(portfolio, WalletKind::Hot);
    }
    None
}

fn add_explicit_wallet_id(portfolio: &Portfolio, new_p: &NewPurchase) -> Option<u64> {
    find_explicit_wallet_id(portfolio, new_p.wallet_name.as_deref())
        .or_else(|| find_wallet_id_from_source(portfolio, new_p.source.as_deref()))
}

fn adjust_explicit_wallet_id(portfolio: &Portfolio, adj: &HoldingAdjust) -> Option<u64> {
    find_explicit_wallet_id(portfolio, adj.wallet_name.as_deref())
}

/// Resolves the wallet an `add_purchases` entry will land in.
///
/// Priority: explicit wallet name -> source hint -> wallet named by an
/// `adjust_holdings` entry for the same symbol -> the unique wallet already
/// holding that symbol -> first wallet.
///
/// The adjust-wallet step matters because the model often emits "add N X"
/// together with "set wallet to old+N" (a purchase plus the resulting absolute
/// balance). Sending the add to a different wallet double-counts the buy: the
/// real Dec-2026 ETH case turned 2.0288 ETH into 2.4326 instead of 2.2307.
fn resolve_add_wallet_id(
    portfolio: &Portfolio,
    patch: &PortfolioPatch,
    new_p: &NewPurchase,
) -> u64 {
    if let Some(id) = add_explicit_wallet_id(portfolio, new_p) {
        return id;
    }

    if let Some(id) = unique_id(
        patch
            .adjust_holdings
            .iter()
            .filter(|a| a.symbol.eq_ignore_ascii_case(&new_p.symbol))
            .filter_map(|a| adjust_explicit_wallet_id(portfolio, a)),
    ) {
        return id;
    }

    if let Some(id) = unique_id(
        portfolio
            .holdings
            .iter()
            .filter(|h| h.symbol.eq_ignore_ascii_case(&new_p.symbol))
            .map(|h| h.wallet_id),
    ) {
        return id;
    }

    portfolio.wallets.first().map(|w| w.id).unwrap_or(1)
}

/// Resolves the wallet an `adjust_holdings` entry targets.
///
/// Priority: explicit wallet name -> wallet named/sourced by an `add_purchases`
/// entry for the same symbol -> first holding of that symbol -> first wallet.
fn resolve_adjust_wallet_id(
    portfolio: &Portfolio,
    patch: &PortfolioPatch,
    adj: &HoldingAdjust,
) -> u64 {
    if let Some(id) = adjust_explicit_wallet_id(portfolio, adj) {
        return id;
    }

    if let Some(id) = unique_id(
        patch
            .add_purchases
            .iter()
            .filter(|p| p.symbol.eq_ignore_ascii_case(&adj.symbol))
            .filter_map(|p| add_explicit_wallet_id(portfolio, p)),
    ) {
        return id;
    }

    portfolio
        .holdings
        .iter()
        .find(|h| h.symbol.eq_ignore_ascii_case(&adj.symbol))
        .map(|h| h.wallet_id)
        .unwrap_or_else(|| portfolio.wallets.first().map(|w| w.id).unwrap_or(1))
}

fn wallet_label(portfolio: &Portfolio, wallet_id: u64) -> Option<String> {
    portfolio
        .wallets
        .iter()
        .find(|w| w.id == wallet_id)
        .map(|w| w.name.clone())
}

fn holding_amount_for(portfolio: &Portfolio, wallet_id: u64, symbol: &str) -> f64 {
    portfolio
        .holdings
        .iter()
        .find(|h| h.wallet_id == wallet_id && h.symbol.eq_ignore_ascii_case(symbol))
        .map(|h| h.amount)
        .unwrap_or(0.0)
}

/// Show the wallet a patch will actually write to. If the model requested a
/// name that could not be matched, mention it so the fallback is visible.
fn wallet_display(portfolio: &Portfolio, explicit: Option<&str>, resolved_id: u64) -> String {
    let resolved = wallet_label(portfolio, resolved_id).unwrap_or_else(|| "?".to_string());
    match clean_wallet_name(explicit) {
        Some(name) if !name.eq_ignore_ascii_case(&resolved) => {
            format!("{resolved} (requested: {name})")
        }
        _ => resolved,
    }
}

fn approx_equal(a: f64, b: f64) -> bool {
    let scale = a.abs().max(b.abs()).max(1.0);
    (a - b).abs() <= scale * 1e-6
}

/// Deterministically cleans and de-duplicates a model-generated patch:
/// uppercase/trim symbols, drop placeholder wallet names, collapse duplicate
/// adds, and keep only the last adjust per (symbol, resolved wallet) and the
/// last modify per purchase id. Returns how many entries were changed/dropped.
fn normalize_patch(patch: &mut PortfolioPatch, portfolio: &Portfolio) -> usize {
    let mut changed = 0;

    for p in &mut patch.add_purchases {
        let symbol = p.symbol.trim().to_uppercase();
        if symbol != p.symbol {
            p.symbol = symbol;
            changed += 1;
        }
        let cleaned = clean_wallet_name(p.wallet_name.as_deref()).map(|s| s.to_string());
        if cleaned != p.wallet_name {
            p.wallet_name = cleaned;
            changed += 1;
        }
    }
    for a in &mut patch.adjust_holdings {
        let symbol = a.symbol.trim().to_uppercase();
        if symbol != a.symbol {
            a.symbol = symbol;
            changed += 1;
        }
        let cleaned = clean_wallet_name(a.wallet_name.as_deref()).map(|s| s.to_string());
        if cleaned != a.wallet_name {
            a.wallet_name = cleaned;
            changed += 1;
        }
    }

    let mut seen_removals = HashSet::new();
    let before = patch.remove_purchase_ids.len();
    patch
        .remove_purchase_ids
        .retain(|id| seen_removals.insert(*id));
    changed += before - patch.remove_purchase_ids.len();

    let mut seen_adds = HashSet::new();
    let before = patch.add_purchases.len();
    let mut kept_adds = Vec::with_capacity(before);
    for p in &patch.add_purchases {
        let key = (
            p.symbol.clone(),
            p.amount.to_bits(),
            p.cost_usd.to_bits(),
            resolve_add_wallet_id(portfolio, patch, p),
            p.source
                .as_deref()
                .map(|s| s.trim().to_lowercase())
                .unwrap_or_default(),
            p.date
                .as_deref()
                .map(|s| s.trim().to_string())
                .unwrap_or_default(),
        );
        if seen_adds.insert(key) {
            kept_adds.push(p.clone());
        }
    }
    changed += before - kept_adds.len();
    patch.add_purchases = kept_adds;

    let before = patch.adjust_holdings.len();
    let mut seen_adjusts = HashSet::new();
    let mut kept_adjusts = Vec::with_capacity(before);
    for a in patch.adjust_holdings.iter().rev() {
        let wallet_id = resolve_adjust_wallet_id(portfolio, patch, a);
        if seen_adjusts.insert((a.symbol.clone(), wallet_id)) {
            kept_adjusts.push(a.clone());
        }
    }
    kept_adjusts.reverse();
    changed += before - kept_adjusts.len();
    patch.adjust_holdings = kept_adjusts;

    let before = patch.modify_purchases.len();
    let mut seen_modifies = HashSet::new();
    let mut kept_modifies = Vec::with_capacity(before);
    for m in patch.modify_purchases.iter().rev() {
        if seen_modifies.insert(m.purchase_id) {
            kept_modifies.push(m.clone());
        }
    }
    kept_modifies.reverse();
    changed += before - kept_modifies.len();
    patch.modify_purchases = kept_modifies;

    changed
}

/// Detects patches that are likely to corrupt balances even though they parse
/// as valid JSON. These warnings are fed back to the model for a retry and are
/// always shown in the confirmation preview.
fn patch_warnings(patch: &PortfolioPatch, portfolio: &Portfolio) -> Vec<String> {
    let mut warnings = Vec::new();

    for p in &patch.add_purchases {
        if let Some(name) = clean_wallet_name(p.wallet_name.as_deref()) {
            if find_explicit_wallet_id(portfolio, Some(name)).is_none() {
                let id = resolve_add_wallet_id(portfolio, patch, p);
                let target = wallet_label(portfolio, id).unwrap_or_else(|| "?".to_string());
                warnings.push(format!(
                    "Add {}: wallet \"{}\" was not found; it will go to \"{}\".",
                    p.symbol, name, target
                ));
            }
        } else if add_explicit_wallet_id(portfolio, p).is_none() && portfolio.wallets.len() > 1 {
            let via_adjust = unique_id(
                patch
                    .adjust_holdings
                    .iter()
                    .filter(|a| a.symbol.eq_ignore_ascii_case(&p.symbol))
                    .filter_map(|a| adjust_explicit_wallet_id(portfolio, a)),
            )
            .is_some();
            let unique_holding = unique_id(
                portfolio
                    .holdings
                    .iter()
                    .filter(|h| h.symbol.eq_ignore_ascii_case(&p.symbol))
                    .map(|h| h.wallet_id),
            )
            .is_some();
            if !via_adjust && !unique_holding {
                let id = resolve_add_wallet_id(portfolio, patch, p);
                let target = wallet_label(portfolio, id).unwrap_or_else(|| "?".to_string());
                warnings.push(format!(
                    "Add {}: wallet not specified and cannot be resolved uniquely; it will go to \"{}\". Set wallet_name explicitly.",
                    p.symbol, target
                ));
            }
        }
    }
    for a in &patch.adjust_holdings {
        if let Some(name) = clean_wallet_name(a.wallet_name.as_deref()) {
            if find_explicit_wallet_id(portfolio, Some(name)).is_none() {
                let id = resolve_adjust_wallet_id(portfolio, patch, a);
                let target = wallet_label(portfolio, id).unwrap_or_else(|| "?".to_string());
                warnings.push(format!(
                    "Adjust {}: wallet \"{}\" was not found; it will modify \"{}\".",
                    a.symbol, name, target
                ));
            }
        } else if adjust_explicit_wallet_id(portfolio, a).is_none() && portfolio.wallets.len() > 1 {
            let via_add = unique_id(
                patch
                    .add_purchases
                    .iter()
                    .filter(|p| p.symbol.eq_ignore_ascii_case(&a.symbol))
                    .filter_map(|p| add_explicit_wallet_id(portfolio, p)),
            )
            .is_some();
            let unique_holding = unique_id(
                portfolio
                    .holdings
                    .iter()
                    .filter(|h| h.symbol.eq_ignore_ascii_case(&a.symbol))
                    .map(|h| h.wallet_id),
            )
            .is_some();
            if !via_add && !unique_holding {
                let id = resolve_adjust_wallet_id(portfolio, patch, a);
                let target = wallet_label(portfolio, id).unwrap_or_else(|| "?".to_string());
                warnings.push(format!(
                    "Adjust {}: wallet not specified and cannot be resolved uniquely; it will modify \"{}\". Set wallet_name explicitly.",
                    a.symbol, target
                ));
            }
        }
    }

    for adj in &patch.adjust_holdings {
        let matching_adds: Vec<&NewPurchase> = patch
            .add_purchases
            .iter()
            .filter(|p| p.symbol.eq_ignore_ascii_case(&adj.symbol))
            .collect();
        if matching_adds.is_empty() {
            continue;
        }

        let adj_wallet = resolve_adjust_wallet_id(portfolio, patch, adj);
        let adj_label =
            wallet_label(portfolio, adj_wallet).unwrap_or_else(|| format!("wallet#{adj_wallet}"));

        let mut add_wallets = Vec::new();
        for p in &matching_adds {
            let id = resolve_add_wallet_id(portfolio, patch, p);
            if !add_wallets.contains(&id) {
                add_wallets.push(id);
            }
        }
        for add_wallet in add_wallets {
            if add_wallet != adj_wallet {
                let add_label = wallet_label(portfolio, add_wallet)
                    .unwrap_or_else(|| format!("wallet#{add_wallet}"));
                warnings.push(format!(
                    "{}: the purchase adds to wallet \"{}\" but the balance adjust targets \"{}\". This can double-count; use the same wallet or remove one operation.",
                    adj.symbol, add_label, adj_label
                ));
            }
        }

        let added_same_wallet: f64 = matching_adds
            .iter()
            .filter(|p| resolve_add_wallet_id(portfolio, patch, p) == adj_wallet)
            .map(|p| p.amount)
            .sum();
        if added_same_wallet > 0.0 {
            let old = holding_amount_for(portfolio, adj_wallet, &adj.symbol);
            if approx_equal(adj.new_amount, old + 2.0 * added_same_wallet) {
                warnings.push(format!(
                    "{}: adjust balance {:.6} equals current {:.6} + twice the added {:.6}; this would double-count the purchase. Use current + added once or remove the adjust.",
                    adj.symbol, adj.new_amount, old, added_same_wallet
                ));
            } else if approx_equal(adj.new_amount, old) {
                warnings.push(format!(
                    "{}: adjust balance {:.6} equals the current balance, which would erase the added purchase in the same patch. Use current + added or remove the adjust.",
                    adj.symbol, adj.new_amount
                ));
            }
        }
    }

    warnings
}

/// Stable hash of the portfolio state that a patch preview was built from.
/// Uses only canonical fields (never HashMap iteration order), so an unrelated
/// read does not change it while any balance/wallet/purchase edit does.
fn portfolio_fingerprint(portfolio: &Portfolio) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut hasher = DefaultHasher::new();

    let mut purchases: Vec<(u64, String, u64, u64, i64, String, Option<String>)> = portfolio
        .purchases
        .iter()
        .map(|p| {
            (
                p.id,
                p.symbol.to_uppercase(),
                p.amount.to_bits(),
                p.cost_usd.to_bits(),
                p.date.timestamp_millis(),
                p.source.clone(),
                p.notes.clone(),
            )
        })
        .collect();
    purchases.sort();
    purchases.hash(&mut hasher);

    let mut wallets: Vec<(u64, String, String, Option<String>)> = portfolio
        .wallets
        .iter()
        .map(|w| {
            (
                w.id,
                w.name.to_lowercase(),
                format!("{:?}", w.kind),
                w.exchange.as_ref().map(|e| e.to_lowercase()),
            )
        })
        .collect();
    wallets.sort();
    wallets.hash(&mut hasher);

    let mut holdings: Vec<(u64, String, u64, usize)> = portfolio
        .holdings
        .iter()
        .map(|h| {
            (
                h.wallet_id,
                h.symbol.to_uppercase(),
                h.amount.to_bits(),
                h.corrections.len(),
            )
        })
        .collect();
    holdings.sort();
    holdings.hash(&mut hasher);

    (
        portfolio.next_purchase_id,
        portfolio.next_wallet_id,
        portfolio.next_holding_id,
    )
        .hash(&mut hasher);

    hasher.finish()
}

/// `cost_usd` on a purchase is the **total** paid, not a unit price. The old
/// summary printed it as `SYM 4.7 @ $333.33`, which reads as a $333/SOL unit
/// price; label the total explicitly and derive the per-unit figure.
fn unit_price_label(amount: f64, cost_usd: f64) -> String {
    if amount.is_finite() && amount > 0.0 && cost_usd.is_finite() {
        format!("≈ {}/unit", fmt_usd_signed(cost_usd / amount))
    } else {
        "unit price n/a".to_string()
    }
}

fn format_patch_summary(
    patch: &PortfolioPatch,
    portfolio: &Portfolio,
    warnings: &[String],
) -> String {
    let mut lines = Vec::new();

    for p in &patch.add_purchases {
        // Show the wallet the patch will actually write to, not a bare "?":
        // silent fallbacks are how a purchase once landed in the wrong wallet.
        let wallet_id = resolve_add_wallet_id(portfolio, patch, p);
        let wallet = wallet_display(portfolio, p.wallet_name.as_deref(), wallet_id);
        let source = p.source.as_deref().unwrap_or("—");
        lines.push(format!(
            "➕ <b>Add</b>: {} {} for {} ({}) (wallet: {}, source: {})",
            html_escape(&p.symbol),
            p.amount,
            fmt_usd_signed(p.cost_usd),
            unit_price_label(p.amount, p.cost_usd),
            html_escape(&wallet),
            html_escape(source)
        ));
    }

    for id in &patch.remove_purchase_ids {
        let info = portfolio
            .purchases
            .iter()
            .find(|p| p.id == *id)
            .map(|p| {
                format!(
                    "{} {} for {} ({})",
                    html_escape(&p.symbol),
                    p.amount,
                    fmt_usd_signed(p.cost_usd),
                    unit_price_label(p.amount, p.cost_usd)
                )
            })
            .unwrap_or_else(|| format!("ID #{id}"));
        lines.push(format!("➖ <b>Remove</b> purchase #{id}: {info}"));
    }

    for adj in &patch.adjust_holdings {
        let wallet_id = resolve_adjust_wallet_id(portfolio, patch, adj);
        let wallet = wallet_display(portfolio, adj.wallet_name.as_deref(), wallet_id);
        lines.push(format!(
            "✏️ <b>Adjust balance</b>: {} → {:.6} (wallet: {})",
            html_escape(&adj.symbol),
            adj.new_amount,
            html_escape(&wallet)
        ));
    }

    for m in &patch.modify_purchases {
        let mut changes = Vec::new();
        if let Some(a) = m.new_amount {
            changes.push(format!("amount={:.6}", a));
        }
        if let Some(c) = m.new_cost_usd {
            changes.push(format!("cost=${:.2}", c));
        }
        if let Some(ref s) = m.new_source {
            changes.push(format!("source={}", html_escape(s)));
        }
        lines.push(format!(
            "🔧 <b>Modify purchase</b> #{}: {}",
            m.purchase_id,
            changes.join(", ")
        ));
    }

    let warnings_section = if warnings.is_empty() {
        String::new()
    } else {
        format!(
            "\n\n⚠️ <b>Check before applying:</b>\n{}",
            warnings
                .iter()
                .map(|w| format!("• {}", html_escape(w)))
                .collect::<Vec<_>>()
                .join("\n")
        )
    };

    format!(
        "🔄 <b>AI Portfolio Patch</b> — {} change(s)\n\n{}{}\n\n<i>Reason: \"{}\"</i>",
        patch.change_count(),
        lines.join("\n"),
        warnings_section,
        html_escape(&patch.description)
    )
}

fn parse_date(s: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .ok()
        .or_else(|| {
            chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
                .ok()
                .and_then(|d| d.and_hms_opt(0, 0, 0))
                .map(|dt| {
                    chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(dt, chrono::Utc)
                })
        })
}

/// Applies an approved patch to the portfolio.
fn apply_patch(portfolio: &mut Portfolio, patch: &PortfolioPatch) {
    // 1. Remove purchases
    portfolio
        .purchases
        .retain(|p| !patch.remove_purchase_ids.contains(&p.id));

    // 2. Modify purchases
    for modify in &patch.modify_purchases {
        if let Some(p) = portfolio
            .purchases
            .iter_mut()
            .find(|p| p.id == modify.purchase_id)
        {
            if let Some(a) = modify.new_amount {
                p.amount = a;
            }
            if let Some(c) = modify.new_cost_usd {
                p.cost_usd = c;
            }
            if let Some(ref s) = modify.new_source {
                p.source = s.clone();
            }
            if let Some(ref n) = modify.new_notes {
                p.notes = Some(n.clone());
            }
            if let Some(ref d) = modify.new_date {
                if let Some(dt) = parse_date(d) {
                    p.date = dt;
                }
            }
        }
    }

    // 3. Add purchases + holdings
    for new_p in &patch.add_purchases {
        let id = portfolio.alloc_purchase_id();
        let wallet_id = resolve_add_wallet_id(portfolio, patch, new_p);

        portfolio.purchases.push(Purchase {
            id,
            symbol: new_p.symbol.to_uppercase(),
            amount: new_p.amount,
            cost_usd: new_p.cost_usd,
            paid_amount: new_p.cost_usd,
            paid_currency: PaidCurrency::Usd,
            date: new_p
                .date
                .as_deref()
                .and_then(parse_date)
                .unwrap_or_else(chrono::Utc::now),
            source: new_p
                .source
                .clone()
                .unwrap_or_else(|| "AI Patch".to_string()),
            notes: new_p.notes.clone(),
            created_at: chrono::Utc::now(),
            corrections: Vec::new(),
        });

        let h = portfolio.holding_mut(wallet_id, &new_p.symbol.to_uppercase());
        h.amount += new_p.amount;
    }

    // 4. Adjust holdings
    for adj in &patch.adjust_holdings {
        let wallet_id = resolve_adjust_wallet_id(portfolio, patch, adj);

        let h = portfolio.holding_mut(wallet_id, &adj.symbol.to_uppercase());
        let old = h.amount;
        if (old - adj.new_amount).abs() > f64::EPSILON {
            h.corrections.push(crate::models::CorrectionEntry {
                at: chrono::Utc::now(),
                field: "amount".into(),
                old_value: old.to_string(),
                new_value: adj.new_amount.to_string(),
                reason: "AI portfolio patch (adjust)".into(),
            });
        }
        h.amount = adj.new_amount;
    }
}

/// Pull the first JSON object out of a model reply that may be wrapped in prose
/// or ```json fences. Falls back to the trimmed input when no braces are found.
fn extract_json_object(s: &str) -> &str {
    let start = s.find('{').unwrap_or(0);
    let end = s.rfind('}').map(|i| i + 1).unwrap_or(s.len());
    if start < end {
        &s[start..end]
    } else {
        s.trim()
    }
}

pub async fn handle_patch_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    config: Arc<Config>,
    patch_store: PatchStore,
    args: String,
) -> anyhow::Result<()> {
    tracing::info!("handle_patch_cmd: user={}, args={:?}", msg.chat.id, args);
    let _ = cmc; // may be used for context enrichment in future
    let user_request = args.trim().to_string();

    if user_request.is_empty() {
        bot.send_message(
            msg.chat.id,
            "🔄 <b>AI Portfolio Corrector</b>\n\n\
             Describe what to change in your portfolio in any language. Examples:\n\
             • <code>/patch I have 0.1 BTC not 0.5, fix it</code>\n\
             • <code>/patch here is my exchange balance: BTC 0.3, ETH 2.1, SOL 15</code>\n\
             • <code>/patch delete purchase #5 and add BTC 0.05 for $5000</code>",
        )
        .parse_mode(ParseMode::Html)
        .await?;
        return Ok(());
    }

    let user_id = msg.from().map(|u| u.id.0).unwrap_or(msg.chat.id.0 as u64);
    // One stable CommandCode session per user conversation so prompt caching
    // works across the writer and critic calls.
    let patch_session_id =
        crate::crypto::ai::commandcode::conversation_session_id("patch", &user_id.to_string());

    let (portfolio_snapshot, portfolio_clone) =
        store.read(user_id, |p| (build_portfolio_snapshot(p), p.clone()));

    if portfolio_clone.purchases.is_empty() && portfolio_clone.holdings.is_empty() {
        bot.send_message(
            msg.chat.id,
            "❌ Your portfolio is empty. Add assets first with /add.",
        )
        .await?;
        return Ok(());
    }

    let loading = bot
        .send_message(msg.chat.id, "🧠 Analyzing your request…")
        .parse_mode(ParseMode::Html)
        .await?;

    let preferred_model = store.read(user_id, |p| p.settings.ai_model_override.clone());
    let current_date = chrono::Utc::now().format("%Y-%m-%d").to_string();

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(60))
        .use_rustls_tls()
        .build()?;

    // We will try up to 3 times to get a valid, approved patch
    let mut draft = String::new();
    let mut last_error = String::new();
    let mut final_patch = String::new();
    let mut approved = false;

    for attempt in 1..=3 {
        let gen_prompt = if attempt == 1 {
            build_patch_generator_prompt(&user_request, &portfolio_snapshot, &current_date)
        } else {
            // Keep the full schema/rules on retries. The old retry prompt only
            // had the error plus the request, so a model that failed once was
            // asked to "fix it" without being told what a valid patch looks
            // like - it often answered with an empty object again.
            format!(
                "Your previous attempt to generate a portfolio patch failed.\n\
                 The Critic or Parser provided this feedback:\n{}\n\n\
                 {}",
                last_error,
                build_patch_generator_prompt(&user_request, &portfolio_snapshot, &current_date)
            )
        };

        // Writer: generate the patch
        draft = match call_fallback_models(
            &client,
            &config,
            &gen_prompt,
            preferred_model.as_deref(),
            &patch_session_id,
        )
        .await
        {
            Ok(d) => d,
            Err(e) => {
                last_error = e.to_string();
                continue;
            }
        };

        // Critic: validate the patch against the portfolio
        let critic_prompt =
            build_patch_critic_prompt(&user_request, &portfolio_snapshot, &draft, &current_date);
        let validated = match call_fallback_models(
            &client,
            &config,
            &critic_prompt,
            preferred_model.as_deref(),
            &patch_session_id,
        )
        .await
        {
            Ok(v) => v,
            Err(_) => draft.clone(), // fallback to Writer draft if Critic fails
        };

        // Extract the JSON object reliably (the model may wrap it in prose/markdown).
        let clean = extract_json_object(&validated);

        // Try to parse the critic's response to check if approved
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(clean) {
            let is_approved = v["approved"].as_bool().unwrap_or(true);
            if is_approved {
                // Critic approved (or returned a bare patch). Extract the inner
                // patch object from `improved_text` when present.
                let candidate = if let Some(imp) = v.get("improved_text") {
                    if imp.is_string() {
                        imp.as_str().unwrap_or("{}").to_string()
                    } else {
                        serde_json::to_string(imp).unwrap_or_else(|_| "{}".to_string())
                    }
                } else {
                    clean.to_string()
                };
                // Guard against an "approved" but empty/no-op result: the model
                // (or a fail-open critic) occasionally returns `{}` on a request
                // that clearly implies changes. Treating that as final is why
                // identical /patch calls sometimes reported "nothing to change"
                // and sometimes worked. Retry instead of accepting emptiness.
                let mut parsed: PortfolioPatch =
                    serde_json::from_str(extract_json_object(&candidate)).unwrap_or_default();
                let dropped = parsed.sanitize();
                if dropped > 0 {
                    tracing::info!(
                        "patch attempt {}: dropped {dropped} degenerate record(s)",
                        attempt
                    );
                }
                if parsed.is_empty() {
                    last_error = "The patch you returned contains no changes. The request \
                        clearly implies adding or editing positions - return the actual \
                        add_purchases / adjust_holdings / modify_purchases, not an empty object."
                        .to_string();
                    tracing::info!("Patch attempt {} approved but empty; retrying", attempt);
                    continue;
                }
                normalize_patch(&mut parsed, &portfolio_clone);
                let warnings = patch_warnings(&parsed, &portfolio_clone);
                if !warnings.is_empty() && attempt < 3 {
                    last_error = format!(
                        "Your previous patch has correctness problems:\n- {}\n\
                         Regenerate a single corrected patch that follows the rules.",
                        warnings.join("\n- ")
                    );
                    tracing::info!(
                        "Patch attempt {} has {} warning(s); retrying: {:?}",
                        attempt,
                        warnings.len(),
                        warnings
                    );
                    continue;
                }
                final_patch = serde_json::to_string(&parsed).unwrap_or(candidate);
                approved = true;
                break;
            } else {
                last_error = v["critique"]
                    .as_str()
                    .unwrap_or("Critic rejected the draft without explanation.")
                    .to_string();
                tracing::info!(
                    "Patch attempt {} rejected by Critic: {}",
                    attempt,
                    last_error
                );
            }
        } else {
            last_error = "Failed to parse the JSON output correctly. Make sure you return ONLY valid JSON without markdown formatting.".to_string();
            tracing::warn!("Patch attempt {} failed parsing. Raw: {}", attempt, clean);
        }
    }

    if !approved && final_patch.is_empty() {
        // Fallback to the last draft if all attempts failed
        final_patch = draft;
    }

    // Extract the final JSON object one last time in case the fallback draft has markdown.
    let clean = extract_json_object(&final_patch);

    let mut patch: PortfolioPatch = match serde_json::from_str::<serde_json::Value>(clean) {
        Ok(v) => {
            // Check if it's the Critic audit format: {"approved":..., "improved_text":...}
            if let Some(imp) = v.get("improved_text") {
                if imp.is_string() {
                    serde_json::from_str(imp.as_str().unwrap_or("{}"))
                        .unwrap_or_else(|_| serde_json::from_value(v.clone()).unwrap_or_default())
                } else {
                    serde_json::from_value(imp.clone())
                        .unwrap_or_else(|_| serde_json::from_value(v.clone()).unwrap_or_default())
                }
            } else {
                serde_json::from_value(v).unwrap_or_default()
            }
        }
        Err(e) => {
            let _ = bot.delete_message(msg.chat.id, loading.id).await;
            tracing::warn!("Failed to parse Critic outer JSON: {e}\nRaw: {clean}");
            bot.send_message(
                msg.chat.id,
                "❌ AI returned an invalid patch structure. Try rephrasing your request.",
            )
            .await?;
            return Ok(());
        }
    };

    let dropped = patch.sanitize();
    if dropped > 0 {
        tracing::info!("patch: dropped {dropped} degenerate record(s)");
    }
    normalize_patch(&mut patch, &portfolio_clone);
    let warnings = patch_warnings(&patch, &portfolio_clone);

    if patch.is_empty() {
        let _ = bot.delete_message(msg.chat.id, loading.id).await;
        let mut body = String::from(
            "ℹ️ Couldn't extract any portfolio changes from that request. \
             The model occasionally returns an empty answer - please send it again.",
        );
        if dropped > 0 {
            body.push_str(
                "\n\n⚠️ Some records were rejected: unknown/zero ticker, amount or USD cost.\nIf you converted from another currency, state the rate (e.g. <code>1$ = 3 BYN</code>) so the cost can be filled in.",
            );
        }
        if !patch.description.trim().is_empty() {
            body.push_str(&format!("\n\n<i>{}</i>", html_escape(&patch.description)));
        }
        bot.send_message(msg.chat.id, body)
            .parse_mode(ParseMode::Html)
            .await?;
        return Ok(());
    }

    let summary = format_patch_summary(&patch, &portfolio_clone, &warnings);
    let token = generate_token();
    let fingerprint = portfolio_fingerprint(&portfolio_clone);

    // A newer preview supersedes any older one for this user: drop stale
    // entries so an obsolete "Apply" button can never be confirmed after
    // the portfolio has moved on.
    invalidate_pending_for_user(&patch_store, user_id);
    patch_store.insert(
        token.clone(),
        PendingPatch::new(user_id, patch, fingerprint),
    );

    let _ = bot.delete_message(msg.chat.id, loading.id).await;
    bot.send_message(msg.chat.id, &summary)
        .parse_mode(ParseMode::Html)
        .reply_markup(keyboards::patch_confirm_menu(&token))
        .await?;

    Ok(())
}

pub async fn handle_patch_confirm(
    bot: Bot,
    chat_id: ChatId,
    user_id: u64,
    token: &str,
    store: Arc<Store>,
    patch_store: PatchStore,
) -> anyhow::Result<()> {
    let pending = match patch_store.remove(token) {
        Some((_, p)) => p,
        None => {
            bot.send_message(
                chat_id,
                "⏰ Patch expired or already applied (10-minute timeout).",
            )
            .await?;
            return Ok(());
        }
    };

    if pending.user_id != user_id {
        bot.send_message(chat_id, "⛔ This patch belongs to another user.")
            .await?;
        return Ok(());
    }

    if pending.is_expired() {
        bot.send_message(chat_id, "⏰ Patch expired (10-minute timeout).")
            .await?;
        return Ok(());
    }

    let count = pending.patch.change_count();
    let stale = store.write(user_id, |p| {
        if portfolio_fingerprint(p) != pending.portfolio_fingerprint {
            return true;
        }
        apply_patch(p, &pending.patch);
        false
    });
    if stale {
        tracing::warn!(
            "Patch confirm rejected for user {user_id}: portfolio changed since preview"
        );
        bot.send_message(
            chat_id,
            "⚠️ Your portfolio changed after this preview was generated, so the patch was NOT applied.\nSend /patch again to build a fresh preview.",
        )
        .await?;
        return Ok(());
    }

    // Trigger backup
    crate::bot::handlers::portfolio::auto_backup_silent(&bot, &store, user_id).await;

    bot.send_message(
        chat_id,
        format!(
            "✅ Patch applied: <b>{count}</b> change(s) written to your portfolio.\n\
                 Backup updated automatically."
        ),
    )
    .parse_mode(ParseMode::Html)
    .reply_markup(keyboards::main_menu())
    .await?;

    Ok(())
}

pub async fn handle_patch_cancel(
    bot: Bot,
    chat_id: ChatId,
    token: &str,
    patch_store: PatchStore,
) -> anyhow::Result<()> {
    patch_store.remove(token);
    bot.send_message(chat_id, "❌ Patch cancelled. No changes were made.")
        .reply_markup(keyboards::main_menu())
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patch_with_desc(desc: &str) -> PortfolioPatch {
        PortfolioPatch {
            description: desc.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn patch_summary_labels_cost_as_total_not_unit_price() {
        // Real Nov-2026 case: 1000 BYN at 3 BYN/USD -> $333.33 total for
        // 4.728187 SOL (~$70.51/SOL). The old `@ $333.33` read as a unit price.
        let patch = PortfolioPatch {
            add_purchases: vec![add("SOL", 4.728_187, 333.33)],
            description: "convert".into(),
            ..Default::default()
        };
        let s = format_patch_summary(&patch, &Portfolio::default(), &[]);
        assert!(!s.contains("@ $333.33"), "unit-price-looking output: {s}");
        assert!(s.contains("for $333.33"), "total must be explicit: {s}");
        assert!(s.contains("$70.50/unit"), "per-unit must be derived: {s}");
    }

    #[test]
    fn patch_summary_handles_zero_amount_without_dividing() {
        let mut patch = PortfolioPatch::default();
        patch.add_purchases.push(add("BTC", 0.0, 100.0));
        let s = format_patch_summary(&patch, &Portfolio::default(), &[]);
        assert!(s.contains("unit price n/a"), "must not divide by zero: {s}");
        assert!(!s.contains("inf"), "must not print inf: {s}");
    }

    #[test]
    fn newer_preview_invalidates_older_pending_for_same_user() {
        let store = new_patch_store();
        store.insert(
            "old".into(),
            PendingPatch::new(7, patch_with_desc("old"), 0),
        );
        store.insert(
            "keep".into(),
            PendingPatch::new(9, patch_with_desc("other"), 0),
        );

        invalidate_pending_for_user(&store, 7);
        store.insert(
            "new".into(),
            PendingPatch::new(7, patch_with_desc("new"), 0),
        );

        assert!(store.get("old").is_none(), "stale patch must be dropped");
        assert!(store.get("new").is_some(), "fresh patch must be kept");
        assert!(store.get("keep").is_some(), "other users are untouched");
        assert_eq!(store.len(), 2);
    }

    fn holding_amount(p: &Portfolio, symbol: &str) -> f64 {
        p.holdings
            .iter()
            .filter(|h| h.symbol.eq_ignore_ascii_case(symbol))
            .map(|h| h.amount)
            .sum()
    }

    fn add(symbol: &str, amount: f64, cost_usd: f64) -> crate::models::NewPurchase {
        crate::models::NewPurchase {
            symbol: symbol.into(),
            amount,
            cost_usd,
            wallet_name: None,
            source: None,
            notes: None,
            date: None,
        }
    }

    fn wallet(id: u64, name: &str, kind: crate::models::WalletKind) -> crate::models::Wallet {
        crate::models::Wallet {
            id,
            name: name.into(),
            kind,
            address: None,
            network: None,
            exchange: None,
            monitored: false,
            last_balance: Default::default(),
            last_checked: None,
        }
    }

    #[test]
    fn extract_json_object_pulls_object_from_wrapped_text() {
        assert_eq!(
            extract_json_object("Sure!\n```json\n{\"a\":1}\n```\nthanks"),
            "{\"a\":1}"
        );
        assert_eq!(extract_json_object("  {}  "), "{}");
        assert_eq!(extract_json_object(""), "");
    }

    #[test]
    fn apply_patch_add_increments_holding_and_records_purchase() {
        let mut p = Portfolio::default();
        let patch = PortfolioPatch {
            add_purchases: vec![add("ETH", 0.05, 100.0)],
            description: "buy".into(),
            ..Default::default()
        };
        apply_patch(&mut p, &patch);
        assert!((holding_amount(&p, "ETH") - 0.05).abs() < 1e-12);
        assert_eq!(p.purchases.len(), 1);
        assert_eq!(p.purchases[0].symbol, "ETH");
    }

    #[test]
    fn apply_patch_add_then_adjust_same_symbol_sets_absolute() {
        // The dominant AI pattern (seen in real logs): "add N of X" together
        // with "set X to <final>". The explicit absolute adjust must win, so
        // the holding is the final number, not old+N+final (no double count).
        let mut p = Portfolio::default();
        let patch0 = PortfolioPatch {
            add_purchases: vec![add("ETH", 0.104439, 200.0)],
            description: "seed".into(),
            ..Default::default()
        };
        apply_patch(&mut p, &patch0);

        let patch = PortfolioPatch {
            add_purchases: vec![add("ETH", 0.055088, 100.0)],
            adjust_holdings: vec![crate::models::HoldingAdjust {
                symbol: "ETH".into(),
                wallet_name: None,
                new_amount: 0.159527,
            }],
            description: "add + reconcile".into(),
            ..Default::default()
        };
        apply_patch(&mut p, &patch);

        assert!(
            (holding_amount(&p, "ETH") - 0.159527).abs() < 1e-12,
            "absolute adjust must win, got {}",
            holding_amount(&p, "ETH")
        );
        // The purchase record is still persisted for cost-basis/audit.
        assert_eq!(p.purchases.len(), 2);
        // Because the add made the holding exactly the adjust target, there is
        // no net correction to record (old == new after the add).
        let corrections: usize = p.holdings.iter().map(|h| h.corrections.len()).sum();
        assert_eq!(corrections, 0);
    }

    #[test]
    fn apply_patch_add_without_wallet_lands_in_adjust_wallet_no_double_count() {
        // Real Dec-2026 regression: the model emitted "add 0.2019 ETH" (wallet:
        // null) plus "set exchange ETH to 1.517227" (= old exchange + 0.2019).
        // The add defaulted to the FIRST wallet (a cold wallet), while the
        // adjust targeted exchange, so the purchase was counted twice and the
        // total went 2.0288 → 2.4326 instead of 2.2307.
        let mut p = Portfolio::default();
        p.wallets
            .push(wallet(1, "ledger", crate::models::WalletKind::Cold));
        p.wallets
            .push(wallet(2, "exchange", crate::models::WalletKind::Exchange));
        p.holding_mut(1, "ETH").amount = 0.713473;
        p.holding_mut(2, "ETH").amount = 1.315327;

        let patch = PortfolioPatch {
            add_purchases: vec![add("ETH", 0.2019, 281.24)],
            adjust_holdings: vec![crate::models::HoldingAdjust {
                symbol: "ETH".into(),
                wallet_name: Some("exchange".into()),
                new_amount: 1.517227,
            }],
            description: "buy + reconcile".into(),
            ..Default::default()
        };
        apply_patch(&mut p, &patch);

        let exchange = p
            .holdings
            .iter()
            .find(|h| h.wallet_id == 2 && h.symbol == "ETH")
            .map(|h| h.amount)
            .unwrap();
        let ledger = p
            .holdings
            .iter()
            .find(|h| h.wallet_id == 1 && h.symbol == "ETH")
            .map(|h| h.amount)
            .unwrap();
        assert!(
            (ledger - 0.713473).abs() < 1e-9,
            "cold wallet must not change: {ledger}"
        );
        assert!(
            (exchange - 1.517227).abs() < 1e-9,
            "buy must land on exchange: {exchange}"
        );
        assert!(
            (holding_amount(&p, "ETH") - 2.2307).abs() < 1e-9,
            "total must be old + 0.2019, not double: {}",
            holding_amount(&p, "ETH")
        );
    }

    #[test]
    fn patch_summary_shows_resolved_wallet_instead_of_question_mark() {
        let mut p = Portfolio::default();
        p.wallets
            .push(wallet(1, "ledger", crate::models::WalletKind::Cold));
        p.wallets
            .push(wallet(2, "exchange", crate::models::WalletKind::Exchange));

        let patch = PortfolioPatch {
            add_purchases: vec![add("ETH", 0.2019, 281.24)],
            adjust_holdings: vec![crate::models::HoldingAdjust {
                symbol: "ETH".into(),
                wallet_name: Some("exchange".into()),
                new_amount: 1.517227,
            }],
            description: "buy".into(),
            ..Default::default()
        };
        let s = format_patch_summary(&patch, &p, &[]);
        assert!(s.contains("wallet: exchange"), "must name the wallet: {s}");
        assert!(
            !s.contains("wallet: ?"),
            "no silent fallback in preview: {s}"
        );
    }

    #[test]
    fn normalize_cleans_symbols_placeholders_and_duplicates() {
        let mut p = Portfolio::default();
        p.wallets
            .push(wallet(1, "ledger", crate::models::WalletKind::Cold));
        let mut patch = PortfolioPatch {
            add_purchases: vec![
                crate::models::NewPurchase {
                    symbol: " eth ".into(),
                    wallet_name: Some("unknown".into()),
                    ..add("eth", 0.5, 100.0)
                },
                crate::models::NewPurchase {
                    symbol: "ETH".into(),
                    wallet_name: None,
                    ..add("eth", 0.5, 100.0)
                },
            ],
            adjust_holdings: vec![
                crate::models::HoldingAdjust {
                    symbol: "eth".into(),
                    wallet_name: Some("?".into()),
                    new_amount: 1.0,
                },
                crate::models::HoldingAdjust {
                    symbol: "ETH".into(),
                    wallet_name: None,
                    new_amount: 2.0,
                },
            ],
            remove_purchase_ids: vec![3, 3, 4],
            ..Default::default()
        };

        let changed = normalize_patch(&mut patch, &p);
        assert!(changed > 0);
        assert_eq!(patch.add_purchases.len(), 1, "duplicate add collapsed");
        assert_eq!(patch.add_purchases[0].symbol, "ETH");
        assert_eq!(patch.add_purchases[0].wallet_name, None);
        assert_eq!(patch.adjust_holdings.len(), 1, "duplicate adjust collapsed");
        assert_eq!(patch.adjust_holdings[0].symbol, "ETH");
        assert_eq!(patch.adjust_holdings[0].wallet_name, None);
        assert_eq!(patch.adjust_holdings[0].new_amount, 2.0, "last adjust wins");
        assert_eq!(patch.remove_purchase_ids, vec![3, 4]);
    }

    #[test]
    fn resolve_add_uses_source_when_wallet_name_missing() {
        let mut p = Portfolio::default();
        p.wallets
            .push(wallet(1, "ledger", crate::models::WalletKind::Cold));
        p.wallets
            .push(wallet(2, "exchange", crate::models::WalletKind::Exchange));
        let mut new_p = add("ETH", 0.2, 300.0);
        new_p.source = Some("Exchange".into());
        assert_eq!(
            resolve_add_wallet_id(&p, &PortfolioPatch::default(), &new_p),
            2
        );
    }

    #[test]
    fn warnings_flag_add_and_adjust_targeting_different_wallets() {
        let mut p = Portfolio::default();
        p.wallets
            .push(wallet(1, "ledger", crate::models::WalletKind::Cold));
        p.wallets
            .push(wallet(2, "exchange", crate::models::WalletKind::Exchange));
        p.holding_mut(1, "ETH").amount = 1.315327;
        let patch = PortfolioPatch {
            add_purchases: vec![crate::models::NewPurchase {
                wallet_name: Some("ledger".into()),
                ..add("ETH", 0.2, 300.0)
            }],
            adjust_holdings: vec![crate::models::HoldingAdjust {
                symbol: "ETH".into(),
                wallet_name: Some("exchange".into()),
                new_amount: 0.2,
            }],
            ..Default::default()
        };
        let warnings = patch_warnings(&patch, &p);
        assert!(
            warnings.iter().any(|w| w.contains("double-count")),
            "expected cross-wallet warning: {warnings:?}"
        );
    }

    #[test]
    fn warnings_have_no_conflict_for_correct_same_wallet_add_and_adjust() {
        let mut p = Portfolio::default();
        p.wallets
            .push(wallet(1, "ledger", crate::models::WalletKind::Cold));
        p.wallets
            .push(wallet(2, "exchange", crate::models::WalletKind::Exchange));
        p.holding_mut(2, "ETH").amount = 1.315327;
        let patch = PortfolioPatch {
            add_purchases: vec![add("ETH", 0.2019, 281.24)],
            adjust_holdings: vec![crate::models::HoldingAdjust {
                symbol: "ETH".into(),
                wallet_name: Some("exchange".into()),
                new_amount: 1.517227,
            }],
            ..Default::default()
        };
        let warnings = patch_warnings(&patch, &p);
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    }

    #[test]
    fn warnings_flag_unknown_explicit_wallet() {
        let mut p = Portfolio::default();
        p.wallets
            .push(wallet(1, "ledger", crate::models::WalletKind::Cold));
        let patch = PortfolioPatch {
            add_purchases: vec![crate::models::NewPurchase {
                wallet_name: Some("ghost".into()),
                ..add("ETH", 0.2, 300.0)
            }],
            ..Default::default()
        };
        let warnings = patch_warnings(&patch, &p);
        assert!(
            warnings.iter().any(|w| w.contains("ghost")),
            "expected unknown wallet warning: {warnings:?}"
        );
    }

    #[test]
    fn fingerprint_is_stable_and_detects_mutations() {
        let mut p = Portfolio::default();
        p.wallets
            .push(wallet(1, "ledger", crate::models::WalletKind::Cold));
        p.holding_mut(1, "ETH").amount = 1.0;

        let baseline = portfolio_fingerprint(&p);
        assert_eq!(baseline, portfolio_fingerprint(&p));

        p.holding_mut(1, "ETH").amount = 1.1;
        assert_ne!(baseline, portfolio_fingerprint(&p));
    }

    #[test]
    fn apply_patch_adjust_only_overwrites_holding() {
        let mut p = Portfolio::default();
        let seed = PortfolioPatch {
            add_purchases: vec![add("SOL", 2.0, 300.0)],
            description: "seed".into(),
            ..Default::default()
        };
        apply_patch(&mut p, &seed);
        let patch = PortfolioPatch {
            adjust_holdings: vec![crate::models::HoldingAdjust {
                symbol: "SOL".into(),
                wallet_name: None,
                new_amount: 1.5,
            }],
            description: "reconcile".into(),
            ..Default::default()
        };
        apply_patch(&mut p, &patch);
        assert!((holding_amount(&p, "SOL") - 1.5).abs() < 1e-12);
        // A real change (2.0 → 1.5) is auditable as a correction.
        let corrections: usize = p.holdings.iter().map(|h| h.corrections.len()).sum();
        assert_eq!(corrections, 1);
    }
}
