//! Live integration test for the Command Code DeepSeek Flash path.
//!
//! Skipped automatically when `COMMANDCODE_API_KEY` is absent (e.g. in CI).
//! Run explicitly with:
//!   cargo test --test commandcode_real_test -- --nocapture
//!
//! The test intentionally prints only the served model id and metered token
//! counts - never the API key.

use cryptograph::crypto::ai::commandcode::{complete, is_configured, Purpose};
use cryptograph::crypto::ai::prompts::{
    build_ask_prompt_with_budget, build_patch_critic_prompt, build_patch_generator_prompt,
    ASK_CC_PROMPT_CHAR_BUDGET,
};
use cryptograph::models::PortfolioPatch;

/// Mirrors `ai_patch::extract_json_object`: pull the outermost JSON object out
/// of a possibly markdown-wrapped response.
fn strip_json(s: &str) -> &str {
    let start = s.find('{').unwrap_or(0);
    let end = s.rfind('}').map(|i| i + 1).unwrap_or(s.len());
    if start < end {
        &s[start..end]
    } else {
        s.trim()
    }
}

#[tokio::test]
async fn commandcode_real_deepseek_flash_answers() {
    let _ = dotenvy::dotenv();
    if !is_configured() {
        eprintln!("skipping: COMMANDCODE_API_KEY is not configured");
        return;
    }

    let ask = async |prompt: &str| {
        tokio::time::timeout(
            std::time::Duration::from_secs(120),
            complete(Purpose::Ask, prompt, None),
        )
        .await
        .expect("Command Code call timed out")
        .expect("Command Code call failed")
    };

    // 1) Ask path, twice with the same stable prefix: the second call must hit
    //    the prompt cache (stable system block is now above the cache threshold).
    let first = ask("Reply with exactly the word OK and nothing else.").await;
    let second = ask("Reply with exactly the word OK and nothing else.").await;
    println!(
        "CommandCode Ask #1: model={} tokens={} cached={} text={:?}",
        first.model, first.tokens, first.cached_tokens, first.text
    );
    println!(
        "CommandCode Ask #2: model={} tokens={} cached={} text={:?}",
        second.model, second.tokens, second.cached_tokens, second.text
    );
    assert!(!first.text.trim().is_empty(), "empty Ask answer");
    assert!(first.tokens > 0, "no token usage reported");
    assert!(
        second.cached_tokens > 0,
        "prompt cache did not hit on the repeated Ask call (cached={})",
        second.cached_tokens
    );
    assert!(
        first.text.to_lowercase().contains("ok")
            && second.text.to_lowercase().contains("ok"),
        "unexpected Ask text: {:?} / {:?}",
        first.text,
        second.text
    );

    // 2) Patch path: must return a JSON object, not prose/markdown, and the
    //    repeated call must hit the stable-system cache as well.
    let patch_prompt = "Return an empty patch (no changes) with description 'ok'.";
    let patch = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        complete(Purpose::Patch, patch_prompt, None),
    )
    .await
    .expect("Command Code Patch timed out")
    .expect("Command Code Patch failed");
    let patch_second = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        complete(Purpose::Patch, patch_prompt, None),
    )
    .await
    .expect("Command Code Patch #2 timed out")
    .expect("Command Code Patch #2 failed");
    println!(
        "CommandCode Patch #1: model={} tokens={} cached={} text={:?}",
        patch.model, patch.tokens, patch.cached_tokens, patch.text
    );
    println!(
        "CommandCode Patch #2: model={} tokens={} cached={} text={:?}",
        patch_second.model, patch_second.tokens, patch_second.cached_tokens, patch_second.text
    );
    let trimmed = patch.text.trim();
    assert!(trimmed.starts_with('{'), "Patch is not raw JSON: {trimmed}");
    assert!(trimmed.ends_with('}'), "Patch is not a complete JSON object: {trimmed}");
    let parsed: serde_json::Value = serde_json::from_str(trimmed).expect("Patch is not valid JSON");
    assert_eq!(parsed["description"], "ok");
    assert!(
        patch_second.cached_tokens > 0,
        "prompt cache did not hit on the repeated Patch call (cached={})",
        patch_second.cached_tokens
    );
    let parsed2: serde_json::Value =
        serde_json::from_str(patch_second.text.trim()).expect("Patch #2 is not valid JSON");
    assert_eq!(parsed2["description"], "ok");

    // 3) Generic path (used by provider pool delegation) resolves to the same
    //    latest regular DeepSeek Flash model and never a fast variant.
    let generic = tokio::time::timeout(
        std::time::Duration::from_secs(90),
        complete(
            Purpose::Generic,
            "Reply with exactly the word OK and nothing else.",
            None,
        ),
    )
    .await
    .expect("Command Code Generic timed out")
    .expect("Command Code Generic failed");
    println!(
        "CommandCode Generic: model={} tokens={} cached={} text={:?}",
        generic.model, generic.tokens, generic.cached_tokens, generic.text
    );
    assert!(!generic.text.trim().is_empty(), "empty Generic answer");
    assert!(generic.tokens > 0, "no token usage reported");

    for completion in [&first, &second, &patch, &generic] {
        let lower = completion.model.to_lowercase();
        assert!(
            lower.contains("deepseek"),
            "unexpected model: {}",
            completion.model
        );
        assert!(
            lower.contains("flash"),
            "not a Flash model: {}",
            completion.model
        );
        assert!(
            !lower.contains("fast"),
            "paid for a fast variant: {}",
            completion.model
        );
    }
}

/// Real-AI quality checks beyond connectivity:
/// 1) `/ask` grounding: the model must use the live price and date present in
///    the assembled prompt instead of stale training knowledge.
/// 2) `/patch` end-to-end: generator JSON parses into `PortfolioPatch` with the
///    requested numbers, then the critic accepts/corrects it into valid JSON.
#[tokio::test]
async fn commandcode_real_ask_grounding_and_patch_pipeline() {
    let _ = dotenvy::dotenv();
    if !is_configured() {
        eprintln!("skipping: COMMANDCODE_API_KEY is not configured");
        return;
    }

    // ---- 1) /ask grounding ------------------------------------------------
    let question =
        "What is the exact current BTC price in USD and today's date? Answer using the exact numbers provided.";
    let prompt = build_ask_prompt_with_budget(
        question,
        "PORTFOLIO: no holdings",
        "CURRENT MARKET DATA:\nQuotes:\n- Symbol: BTC\n  Price_USD: 64254.82",
        "",
        "No recent news.",
        "",
        "",
        "2026-12-16",
        None,
        None,
        "",
        "en",
        ASK_CC_PROMPT_CHAR_BUDGET,
    );
    let answer = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        complete(Purpose::Ask, &prompt, None),
    )
    .await
    .expect("Command Code grounding Ask timed out")
    .expect("Command Code grounding Ask failed");
    println!(
        "CommandCode grounding: model={} tokens={} cached={} text={:?}",
        answer.model, answer.tokens, answer.cached_tokens, answer.text
    );
    assert!(!answer.text.trim().is_empty(), "empty grounding answer");
    assert!(answer.tokens > 0, "no token usage reported");
    let compact = answer.text.replace([',', ' ', '\u{00a0}'], "");
    assert!(
        compact.contains("64254.82"),
        "Ask did not ground on the live BTC price 64254.82: {:?}",
        answer.text
    );
    let lower = answer.text.to_lowercase();
    assert!(
        lower.contains("2026-12-16")
            || lower.contains("december 16")
            || lower.contains("16 december")
            || lower.contains("dec 16")
            || lower.contains("16.12.2026")
            || lower.contains("16/12/2026"),
        "Ask did not report the injected date 2026-12-16: {:?}",
        answer.text
    );

    // ---- 2) /patch generator -> critic ------------------------------------
    let request = "Добавь покупку 0.5 SOL по 70 USD за единицу (итого 35 USD) сегодня";
    let snapshot = r#"{"purchases":[],"holdings":[],"wallets":[{"id":1,"name":"ledger","kind":"Cold"}]}"#;
    let current_date = "2026-12-16";
    let gen_prompt = build_patch_generator_prompt(request, snapshot, current_date);
    let draft_raw = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        complete(Purpose::Patch, &gen_prompt, None),
    )
    .await
    .expect("Command Code patch generator timed out")
    .expect("Command Code patch generator failed");
    println!(
        "CommandCode patch generator: model={} tokens={} cached={} text={:?}",
        draft_raw.model, draft_raw.tokens, draft_raw.cached_tokens, draft_raw.text
    );
    let mut patch: PortfolioPatch = serde_json::from_str(strip_json(&draft_raw.text))
        .unwrap_or_else(|e| panic!("generator output is not a PortfolioPatch ({e}): {}", draft_raw.text));
    patch.sanitize();
    assert_eq!(
        patch.add_purchases.len(),
        1,
        "expected exactly one added purchase, got: {}",
        draft_raw.text
    );
    let added = &patch.add_purchases[0];
    assert_eq!(added.symbol.to_uppercase(), "SOL");
    assert!((added.amount - 0.5).abs() < 1e-6, "wrong amount: {}", added.amount);
    assert!(
        (added.cost_usd - 35.0).abs() < 0.5,
        "wrong total cost_usd: {}",
        added.cost_usd
    );
    assert_eq!(patch.remove_purchase_ids.len(), 0);
    assert_eq!(patch.adjust_holdings.len(), 0);
    assert!(
        !patch.description.trim().is_empty(),
        "patch description must not be empty"
    );
    if let Some(w) = &added.wallet_name {
        assert!(
            w.eq_ignore_ascii_case("ledger"),
            "unexpected wallet_name: {w}"
        );
    }
    // "сегодня" must resolve against the injected current UTC date.
    assert_eq!(
        added.date.as_deref(),
        Some(current_date),
        "generator did not resolve 'сегодня' to the injected date: {}",
        draft_raw.text
    );
    // Mirror the production pipeline: the critic audits the generator's raw
    // JSON (not a re-serialized struct with extra null fields).
    let draft_json = strip_json(&draft_raw.text).to_string();

    let critic_prompt = build_patch_critic_prompt(request, snapshot, &draft_json, current_date);
    let critic_raw = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        complete(Purpose::Patch, &critic_prompt, None),
    )
    .await
    .expect("Command Code patch critic timed out")
    .expect("Command Code patch critic failed");
    println!(
        "CommandCode patch critic: model={} tokens={} cached={} text={:?}",
        critic_raw.model, critic_raw.tokens, critic_raw.cached_tokens, critic_raw.text
    );
    let critic_val: serde_json::Value = serde_json::from_str(strip_json(&critic_raw.text))
        .unwrap_or_else(|e| panic!("critic output is not JSON ({e}): {}", critic_raw.text));

    // Critic may return the audit envelope {approved, critique, improved_text}
    // or (rarely) a bare patch object. Both must yield a valid final patch.
    let candidate_text = match critic_val.get("improved_text") {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(other) if !other.is_null() => other.to_string(),
        _ => strip_json(&critic_raw.text).to_string(),
    };
    let mut final_patch: PortfolioPatch = serde_json::from_str(strip_json(&candidate_text))
        .unwrap_or_else(|e| {
            panic!(
                "final patch from critic is not a PortfolioPatch ({e}): critic={} candidate={}",
                critic_raw.text, candidate_text
            )
        });
    final_patch.sanitize();
    assert!(
        final_patch.change_count() > 0,
        "critic produced an empty final patch: {}",
        critic_raw.text
    );
    if !final_patch.add_purchases.is_empty() {
        let sol = final_patch
            .add_purchases
            .iter()
            .find(|p| p.symbol.eq_ignore_ascii_case("SOL"))
            .expect("final patch lost the SOL purchase");
        assert!((sol.amount - 0.5).abs() < 1e-6, "critic changed amount: {}", sol.amount);
        assert!(
            (sol.cost_usd - 35.0).abs() < 0.5,
            "critic changed cost_usd: {}",
            sol.cost_usd
        );
    }

    for completion in [&answer, &draft_raw, &critic_raw] {
        let lower = completion.model.to_lowercase();
        assert!(lower.contains("deepseek"), "unexpected model: {}", completion.model);
        assert!(lower.contains("flash"), "not a Flash model: {}", completion.model);
        assert!(!lower.contains("fast"), "paid for a fast variant: {}", completion.model);
    }
}
