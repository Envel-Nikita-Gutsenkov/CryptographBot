pub mod commands;
pub mod handlers;
pub mod keyboards;
pub mod mdv2;
pub mod outbound;
pub mod rich_messages;
pub mod state;
pub mod updates;

use std::sync::Arc;
use teloxide::{
    dispatching::{
        dialogue::{self, InMemStorage},
        UpdateHandler,
    },
    net::Download,
    prelude::*,
    types::ParseMode,
    utils::command::BotCommands,
};

use crate::{
    access::AccessControl,
    config::Config,
    crypto::{BlockchainClient, CryptoClient},
    db::Store,
    models::{AlertCondition, Period},
};
use commands::Command;
use handlers::nlp::{parse, NlpCommand};
use handlers::{new_patch_store, PatchStore};
use state::State;

type MyDialogue = Dialogue<State, InMemStorage<State>>;

pub async fn start(
    bot: Bot,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    blockchain: Arc<BlockchainClient>,
    acl: Arc<AccessControl>,
    config: Arc<Config>,
    sqlite: Arc<crate::db::SqliteStore>,
) {
    let handler = build_handler();
    outbound::init((*sqlite).clone());
    let storage = InMemStorage::<State>::new();
    let patch_store: PatchStore = new_patch_store();
    // Rich messages (`sendRichMessage`) come back inside updates as objects
    // teloxide 0.12 cannot parse; without the repair pass every reply to a
    // forecast/dip/alert card is silently dropped before the filters run.
    let listener = updates::lenient_listener(bot.clone()).await;
    Dispatcher::builder(bot, handler)
        .dependencies(dptree::deps![
            store,
            cmc,
            blockchain,
            acl,
            config,
            storage,
            patch_store,
            sqlite
        ])
        .enable_ctrlc_handler()
        .build()
        .dispatch_with_listener(
            listener,
            teloxide::error_handlers::LoggingErrorHandler::with_custom_text(
                "An error from the update listener",
            ),
        )
        .await;
}

/// Extract `(user_id, command, args)` from an inbound update for the activity
/// journal. Commands become `/name` (bot suffix stripped); free text and other
/// payloads get a coarse label so a bare "text"/"callback" row still records
/// *that* something arrived even if the body is empty.
fn inbound_journal_fields(update: &teloxide::types::Update) -> Option<(u64, String, String)> {
    use teloxide::types::UpdateKind;

    let user_id = update.user().map(|u| u.id.0)?;
    let split = |text: &str| -> (String, String) {
        if let Some(rest) = text.strip_prefix('/') {
            let mut it = rest.splitn(2, char::is_whitespace);
            let raw = it.next().unwrap_or("");
            // `/decide@MyBot` -> `/decide`.
            let name = raw.split('@').next().unwrap_or(raw).to_lowercase();
            let args = it.next().unwrap_or("").trim().to_string();
            (format!("/{name}"), args)
        } else {
            ("text".to_string(), text.trim().to_string())
        }
    };

    match &update.kind {
        UpdateKind::Message(m) | UpdateKind::EditedMessage(m) => {
            if let Some(t) = m.text() {
                let (c, a) = split(t);
                Some((user_id, c, a))
            } else if let Some(cap) = m.caption() {
                Some((user_id, "media".to_string(), cap.to_string()))
            } else {
                Some((user_id, "media".to_string(), String::new()))
            }
        }
        UpdateKind::CallbackQuery(q) => Some((
            user_id,
            "callback".to_string(),
            q.data.clone().unwrap_or_default(),
        )),
        _ => Some((user_id, "other".to_string(), String::new())),
    }
}

fn build_handler() -> UpdateHandler<anyhow::Error> {
    use dptree::case;

    let acl_filter = dptree::entry().filter(
        |update: Update, acl: Arc<AccessControl>, sqlite: Arc<crate::db::SqliteStore>| {
            // One INFO line per update: without it a silently dropped update looks
            // identical to a button that was never pressed, which is how the
            // rich-message callback bug stayed invisible for days.
            let (kind, data) = match &update.kind {
                teloxide::types::UpdateKind::Message(_) => ("message", String::new()),
                teloxide::types::UpdateKind::CallbackQuery(q) => {
                    ("callback", q.data.clone().unwrap_or_default())
                }
                teloxide::types::UpdateKind::EditedMessage(_) => ("edited", String::new()),
                _ => ("other", String::new()),
            };
            // Journal EVERY inbound update before dispatch, whether or not the
            // caller is allowed. This is the single choke point that sees all
            // commands, free-text questions and button presses, so nothing the
            // user sends can go unrecorded.
            if let Some((uid, command, args)) = inbound_journal_fields(&update) {
                let ctx = serde_json::json!({
                    "update_id": update.id,
                    "update_kind": kind,
                })
                .to_string();
                sqlite.record_journal(uid, "inbound", &command, &args, "", "", None, "", &ctx, "");
            }
            match update.user() {
                Some(user) => {
                    let allowed = acl.is_allowed(user.id.0);
                    if allowed {
                        tracing::info!(
                            "update {} {kind} user={} data={data:?}",
                            update.id,
                            user.id
                        );
                    } else {
                        tracing::warn!(
                            "update {} {kind} user={} REJECTED by ACL data={data:?}",
                            update.id,
                            user.id
                        );
                    }
                    allowed
                }
                None => {
                    tracing::warn!("update {} {kind} has no user — dropped", update.id);
                    false
                }
            }
        },
    );

    let commands = teloxide::filter_command::<Command, _>()
        .branch(case![Command::Start].endpoint(handle_start))
        .branch(case![Command::B].endpoint(handle_start))
        .branch(case![Command::Help].endpoint(handle_help))
        .branch(case![Command::Learn].endpoint(handlers::handle_learn_cmd))
        .branch(case![Command::Price(a)].endpoint(handle_price_cmd))
        .branch(case![Command::Long(a)].endpoint(handle_long_cmd))
        .branch(case![Command::Top(a)].endpoint(handle_top_cmd))
        .branch(case![Command::Portfolio].endpoint(handle_portfolio_cmd))
        .branch(case![Command::Pnl].endpoint(handle_pnl_cmd))
        .branch(case![Command::Distribution].endpoint(handle_distribution_cmd))
        .branch(case![Command::Add(a)].endpoint(handle_add_cmd))
        .branch(case![Command::Move(a)].endpoint(handle_move_cmd))
        .branch(case![Command::Correct(a)].endpoint(handle_correct_cmd))
        .branch(case![Command::Adjust(a)].endpoint(handle_adjust_cmd))
        .branch(case![Command::Invested(a)].endpoint(handle_invested_cmd))
        .branch(case![Command::History(a)].endpoint(handle_history_cmd))
        .branch(case![Command::Alert(a)].endpoint(handle_alert_cmd))
        .branch(case![Command::Alerts].endpoint(handle_alerts_cmd))
        .branch(case![Command::Wallet(a)].endpoint(handle_wallet_cmd))
        .branch(case![Command::Watchlist(a)].endpoint(handle_watchlist_cmd))
        .branch(case![Command::Convert(a)].endpoint(handle_convert_cmd))
        .branch(case![Command::Backup].endpoint(handle_backup_cmd))
        .branch(case![Command::Restore].endpoint(handle_restore_cmd))
        .branch(case![Command::Advice].endpoint(handle_advice_cmd))
        .branch(case![Command::Ai(a)].endpoint(handle_ai_cmd))
        .branch(case![Command::Patch(a)].endpoint(handle_patch_cmd_ep))
        .branch(case![Command::Ask(a)].endpoint(handle_ask_cmd_ep))
        .branch(case![Command::Thread(a)].endpoint(handle_thread_cmd_ep))
        .branch(case![Command::Calendar(a)].endpoint(handle_calendar_cmd_ep))
        .branch(case![Command::Forecast(a)].endpoint(handle_forecast_cmd))
        .branch(case![Command::Dip(a)].endpoint(handle_dip_cmd))
        .branch(case![Command::Sniper(a)].endpoint(handle_sniper_cmd))
        .branch(case![Command::Bottom(a)].endpoint(handle_bottom_cmd))
        .branch(case![Command::Analyze(a)].endpoint(handle_analyze_cmd))
        .branch(case![Command::Ladder(a)].endpoint(handle_ladder_cmd))
        .branch(case![Command::Decide(a)].endpoint(handle_decide_cmd))
        .branch(case![Command::Journal(a)].endpoint(handle_journal_cmd))
        .branch(case![Command::Memo(a)].endpoint(handle_memo_cmd))
        .branch(case![Command::Goal(a)].endpoint(handle_goal_cmd))
        .branch(case![Command::Plan(a)].endpoint(handle_plan_cmd))
        .branch(case![Command::News(a)].endpoint(handle_news_cmd))
        .branch(case![Command::Trade(a)].endpoint(handle_trade_cmd))
        .branch(case![Command::TradeTask(a)].endpoint(handle_tradetask_cmd))
        .branch(case![Command::Task(a)].endpoint(handle_tradetask_cmd))
        .branch(case![Command::Stats].endpoint(handle_stats_cmd))
        .branch(case![Command::Settings].endpoint(handle_settings_cmd))
        .branch(case![Command::Model(a)].endpoint(handle_model_cmd))
        .branch(case![Command::Aihealth].endpoint(handle_aihealth_cmd))
        .branch(case![Command::Allow(a)].endpoint(handle_allow_cmd))
        .branch(case![Command::Revoke(a)].endpoint(handle_revoke_cmd))
        .branch(case![Command::Reset].endpoint(handle_reset_cmd))
        .branch(case![Command::Fng].endpoint(handle_fng_cmd))
        .branch(case![Command::Acl].endpoint(handle_acl_cmd))
        .branch(case![Command::Cancel].endpoint(handle_cancel))
        .branch(case![Command::Ver].endpoint(handle_ver));

    // Callbacks without a `Dialogue` branch before `dialogue::enter` below.
    // Rich-message callbacks (`sendRichMessage`) arrive with `q.message == None`,
    // so teloxide's `GetChatId` cannot resolve a chat and `dialogue::enter` (a
    // `filter_map`) drops the update.
    let callbacks = Update::filter_callback_query()
        .branch(
            dptree::filter(|q: CallbackQuery| {
                q.data
                    .as_deref()
                    .map(|d| {
                        d == "plan"
                            || d.starts_with("plan:")
                            || d.starts_with("goal:confirm:")
                            || d.starts_with("goal:keep:")
                    })
                    .unwrap_or(false)
            })
            .endpoint(handle_plan_cb),
        )
        .branch(
            dptree::filter(|q: CallbackQuery| {
                q.data.as_deref().unwrap_or("").starts_with("setting")
            })
            .endpoint(handle_settings_cb),
        )
        .branch(
            dptree::filter(|q: CallbackQuery| q.data.as_deref().unwrap_or("").starts_with("fc:"))
                .endpoint(handle_forecast_cb),
        )
        .branch(
            dptree::filter(|q: CallbackQuery| q.data.as_deref().unwrap_or("").starts_with("dip:"))
                .endpoint(handle_dip_cb),
        )
        .branch(
            dptree::filter(|q: CallbackQuery| q.data.as_deref().unwrap_or("").starts_with("snp:"))
                .endpoint(handle_sniper_cb),
        )
        .branch(
            dptree::filter(|q: CallbackQuery| {
                q.data.as_deref().unwrap_or("").starts_with("learn:")
            })
            .endpoint(handlers::learn::handle_learn_callback),
        )
        .branch(
            dptree::filter(|q: CallbackQuery| q.data.as_deref().unwrap_or("").starts_with("long:"))
                .endpoint(handlers::handle_long_callback),
        )
        .branch(
            dptree::filter(|q: CallbackQuery| q.data.as_deref().unwrap_or("").starts_with("aih:"))
                .endpoint(handlers::handle_aihealth_callback),
        )
        .branch(
            dptree::filter(|q: CallbackQuery| q.data.as_deref().unwrap_or("").starts_with("btm:"))
                .endpoint(handle_bottom_cb),
        )
        .branch(
            dptree::filter(|q: CallbackQuery| q.data.as_deref().unwrap_or("").starts_with("ana:"))
                .endpoint(handle_analyze_cb),
        )
        .branch(
            dptree::filter(|q: CallbackQuery| q.data.as_deref().unwrap_or("").starts_with("lad:"))
                .endpoint(handle_ladder_cb),
        );
    // The generic callback handler needs `MyDialogue` (alert/wallet/AI wizard
    // flows), so it stays inside a dialogue context. Those buttons always sit on
    // regular messages, which do carry a `message`.
    let dialogue_callbacks = Update::filter_callback_query().branch(
        dialogue::enter::<Update, InMemStorage<State>, State, _>().endpoint(handle_callback),
    );
    // Last resort: a callback that no branch above recognised (or that the
    // dialogue filter dropped) must still answer Telegram and explain itself,
    // otherwise the client keeps a dead spinner and the user sees nothing.
    let callback_fallback = Update::filter_callback_query()
        .filter(|q: CallbackQuery| {
            tracing::warn!(
                "unhandled callback data={:?} in_place={}",
                q.data,
                q.message.is_some()
            );
            true
        })
        .endpoint(|bot: Bot, q: CallbackQuery| async move {
            let _ = bot.answer_callback_query(&q.id).await;
            let (chat, _) = handlers::forecast::callback_target(&q);
            let _ = bot
                .send_message(
                    chat,
                    format!("⚠️ Unhandled button: {}", q.data.as_deref().unwrap_or("?")),
                )
                .await;
            Ok::<(), anyhow::Error>(())
        });
    let documents = Message::filter_document().endpoint(handle_document);
    let text_msgs = Message::filter_text().endpoint(handle_text);
    // Last resort for plain text in a state that has no wizard branch
    // (`TransferStep*`, `AwaitingRestoreConfirm`, `Correcting*`). Without it
    // those states silently swallow every message forever.
    let stuck_text = Message::filter_text().endpoint(handle_stuck_state);

    let messages = Update::filter_message()
        .branch(documents)
        // Commands live OUTSIDE `State::Idle`: a wizard waiting for input must
        // never lock the user out of `/cancel`, `/reset`, `/ver` and friends.
        .branch(commands)
        .branch(case![State::Idle].branch(text_msgs))
        .branch(case![State::AiWizard].endpoint(handlers::ai::handle_ai_wizard))
        .branch(case![State::AlertStep1].endpoint(handlers::alert::handle_alert_step1))
        .branch(
            case![State::AlertStep2 { symbol, condition }]
                .endpoint(handlers::alert::handle_alert_step2),
        )
        .branch(
            case![State::AlertStep3 {
                symbol,
                condition,
                threshold,
                period
            }]
            .endpoint(handlers::alert::handle_alert_step3),
        )
        .branch(case![State::WalletStep1].endpoint(handlers::wallet::handle_wallet_step1))
        .branch(
            case![State::WalletStep2 { name, kind }]
                .endpoint(handlers::wallet::handle_wallet_step2),
        )
        .branch(stuck_text);

    // dptree: `a.branch(b)` runs `b` only when `a` succeeds. The root must be
    // `entry()` (always succeeds); branching directly off
    // `Update::filter_callback_query()` drops every message update that fails
    // that filter and leaves the bot mute.
    let main_chain = dptree::entry()
        .branch(callbacks)
        .branch(dialogue_callbacks)
        .branch(callback_fallback)
        .branch(dialogue::enter::<Update, InMemStorage<State>, State, _>().branch(messages));

    acl_filter.branch(main_chain)
}

// ── Command endpoints ─────────────────────────────────────────────────────────

async fn handle_start(bot: Bot, msg: Message) -> anyhow::Result<()> {
    bot.send_message(
        msg.chat.id,
        "🤖 *Cryptograph* — your crypto intelligence bot\\.\n\n\
         Use the buttons below or type commands directly\\.",
    )
    .parse_mode(ParseMode::MarkdownV2)
    .reply_markup(keyboards::main_menu())
    .await?;
    Ok(())
}

async fn handle_allow_cmd(
    bot: Bot,
    msg: Message,
    acl: Arc<AccessControl>,
    args: String,
) -> anyhow::Result<()> {
    handlers::handle_allow(bot, msg, acl, args).await
}

async fn handle_revoke_cmd(
    bot: Bot,
    msg: Message,
    acl: Arc<AccessControl>,
    args: String,
) -> anyhow::Result<()> {
    handlers::handle_revoke(bot, msg, acl, args).await
}

async fn handle_acl_cmd(bot: Bot, msg: Message, acl: Arc<AccessControl>) -> anyhow::Result<()> {
    handlers::handle_acl_list(bot, msg, acl).await
}

async fn handle_history_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    config: Arc<Config>,
    args: String,
) -> anyhow::Result<()> {
    handlers::handle_purchase_history_cmd(bot, msg, store, config, args).await
}

// Telegram caps a single message at 4096 characters. The reference outgrew
// that, so one big string made `/help` fail with "message is too long" and
// nothing was delivered. It is split into logical parts (each < 4096) that
// `handle_help` sends in order; `help_parts_fit_in_one_telegram_message` guards
// the limit so a future addition cannot silently break `/help` again.
//
// HTML parse mode: far more forgiving than MarkdownV2 (no need to escape
// (), [], |, +, ., #, ! …). Only <, > and & must be entity-escaped.
const HELP_PART1: &str = "🤖 <b>Cryptograph Bot Command Reference</b>\n\n\
                     📈 <b>Market Intelligence</b>\n\
                     • <code>/price</code> [SYMS] — Get current quotes (e.g. <code>/price BTC ETH SOL</code>)\n\
                     • <code>/long</code> [SYMS] — Long-range view: 90/180/360-day change, window low/high and where the price sits in that range (e.g. <code>/long BTC ETH SOL LINK</code>)\n\
                     • <code>/top</code> [N] — Top N coins by 24h volume (e.g. <code>/top 10</code>)\n\
                     • <code>/convert</code> [AMT] [FROM] [TO] — Currency converter (e.g. <code>/convert 100 BYN BTC</code>)\n\n\
                     💼 <b>Portfolio Management</b>\n\
                     • <code>/portfolio</code> — Text overview of assets, values, P&amp;L\n\
                     • <code>/pnl</code> — Send P&amp;L breakdown infographic chart\n\
                     • <code>/distribution</code> — Send asset allocation pie chart\n\
                     • <code>/add</code> [SYM] [AMT] [COST] [WALLET] — Record purchase (e.g. <code>/add BTC 0.01 600 exchange:binance</code>)\n\
                     • <code>/move</code> [SYM] [AMT] <code>from:W</code> <code>to:W</code> [fee:AMT] — Transfer (e.g. <code>/move BTC 0.1 from:binance to:ledger fee:0.0001</code>)\n\
                     • <code>/adjust</code> [W] [SYM] [AMT] — Manually set balance (e.g. <code>/adjust wallet:ledger BTC 0.05</code>)\n\
                     • <code>/correct</code> <code>#ID</code> [field] [value] — Edit purchase record (e.g. <code>/correct #1 amount 0.02</code>)\n\
                     • <code>/history</code> [SYM] — Purchase history (e.g. <code>/history BTC</code>)\n\
                     • <code>/watchlist</code> — Watchlist: <code>add SYM</code> | <code>remove SYM</code> | <code>list</code>\n\
                     • <code>/invested</code> [SYM] [AMT] — Manually set total invested (e.g. <code>/invested BTC 5000</code>)\n\
                     🔔 <b>Price Alerts</b>\n\
                     • <code>/alert list</code> — View all configured price alerts\n\
                     • <code>/alert add</code> [SYM] [COND] [cooldown:Nh] — Add price alert:\n\
                     \u{200b}  ├  <code>BTC &lt; 60000</code> — Below 60k\n\
                     \u{200b}  ├  <code>ETH &gt; 4000</code> — Above 4k\n\
                     \u{200b}  ├  <code>BTC 24h &lt; -5%</code> — 24h drop over 5%\n\
                     \u{200b}  └  (Example: <code>/alert add BTC &gt; 150000 cooldown:6h</code>)\n\
                     • <code>/alert del</code> [ID] — Delete price alert (e.g. <code>/alert del 1</code>)\n\n\
                     👛 <b>Wallets</b>\n\
                     • <code>/wallet list</code> — List all wallets and balances\n\
                     • <code>/wallet add</code> <code>kind:NAME</code> [SYM] [ADDR] — Add wallet (e.g. <code>/wallet add cold:ledger BTC bc1q...</code>)\n\
                     • <code>/wallet refresh</code> — Force balance update from blockchain";

const HELP_PART2: &str = "🧠 <b>AI Assistant</b>\n\
                     • <code>/ai</code> [SYM] — Deep market analysis (e.g. <code>/ai BTC</code>)\n\
                     • <code>/ai set</code> [SYMS] — Set multi-asset watchlist (e.g. <code>/ai set BTC ETH SOL</code>)\n\
                     • <code>/patch</code> [text] — AI portfolio corrector (e.g. <code>/patch I have 0.1 BTC not 0.5</code>)\n\
                     • <code>/ask [question]</code> — Ask AI about your portfolio + market (e.g. <code>/ask should I buy SOL?</code>). Plain text works too; reply to any message (mine or yours) to continue the dialogue\n\
                     • <code>/forecast</code> [SYMS] — Deterministic forecast for 1/3/5/7/14/30/90/180 days + your avg entry vs the dip band (e.g. <code>/forecast BTC ETH</code>); <code>/forecast verify</code> — backtest on realized history\n\
                     • <code>/dip</code> [SYMS] — Dip zones, P(touch level within 7/14/30/90d) and a buy-the-dip verdict vs your average entry (e.g. <code>/dip BTC</code>)\n\
                     • <code>/sniper</code> [SYMS] — Hardcore Dip Sniper: cash pool, three left-tail limit buckets, P(touch) and the resulting average entry; <code>/sniper cash 1000</code> | <code>/sniper protect on|off</code> | <code>/sniper alerts on|off</code>\n\
                     • <code>/bottom</code> [SYMS] — Bottom radar: an explicit is-this-the-bottom, should-I-buy verdict with a concrete buy level and a 0–100 bottom score (works for coins you do not hold yet)\n\
                     • <code>/analyze</code> [SYMS] — One-screen plan that merges forecast + dip + sniper + bottom: spot vs your average, realistic top-up levels, and a single verdict with an <b>Action:</b> line (e.g. <code>/analyze BTC ETH</code>)\n\
                     • <code>/ladder</code> [SYMS] [BUDGET] — Interactive limit-trap planner: defaults to the coins you hold + any coin named in an active buy goal, a budget (also from the goal), and a table of staged buy limits below spot with P(touch) and the resulting blended average (e.g. <code>/ladder BTC ETH 500</code>)\n\
                     • <code>/memo [text]</code> — AI memory note (e.g. <code>/memo invest 100 USD at a time</code>); <code>/memo list</code> | <code>/memo del N</code>\n\
                     • <code>/goal [text]</code> — Proactive goal; AI alerts you when market conditions fit (e.g. <code>/goal want to spend 400 USD on crypto this month</code>); <code>/goal list</code> | <code>/goal progress N text</code> | <code>/goal done N</code> | <code>/goal del N</code>\n\
                     • <code>/plan</code> — Plan dashboard menu; <code>/plan status</code> | <code>/plan check</code> (ask the AI about your plan now) | <code>/plan ask question</code>\n\
                     • <code>/advice</code> — Long-term investment intelligence &amp; market sentiment\n\
                     📰 <b>News</b>\n\
                     • <code>/news</code> [SYM] — Recent crypto news (e.g. <code>/news BTC</code>)\n\
                     • <code>/fng</code> — Fear &amp; Greed Index";

const HELP_PART3: &str = "📊 <b>Trading (commander mode)</b>\n\
                     • <code>/trade list</code> — Allocations, constraints, rules, PnL\n\
                     • <code>/trade pnl</code> — Realized + mark-to-market PnL\n\
                     • <code>/trade allocate</code> [SYM] [AMT] — Set monthly budget\n\
                     • <code>/trade rule</code> [add|del] — Trading rules (dip %, ceiling, etc.)\n\
                     • <code>/tradetask list</code> — Standing advisor instructions\n\
                     • <code>/tradetask add</code> [--name N] [--assets SYMS] — Add a task\n\
                     • <code>/tradetask advise</code> — Run advisor now\n\
                     ⚙️ <b>System &amp; Security</b>\n\
                     • <code>/settings</code> — Interactive settings menu (includes /stats)\n\
                     • <code>/model</code> — Select AI model: <code>list</code> | <code>set N</code>\n\
                     • <code>/ver</code> — Show bot build version/hash
\
                     • <code>/journal</code> [N] [kind] — Admin: audit the last N decisions/answers; also <code>stats</code>, <code>grade [days]</code>, <code>prune [keep]</code>
\
                     • <code>/learn</code> — 🎓 Interactive guided tour of every feature (buttons only)
                     • <code>/backup</code> — Export JSON backup file\n\
                     • <code>/restore</code> — Restore from JSON backup file (send file after command)\n\
                     • <code>/reset</code> — Admin: reset stats and caches (news, milestones, health); portfolio is kept\n\
                     • <code>/cancel</code> — Cancel current dialog state";

async fn handle_help(bot: Bot, msg: Message) -> anyhow::Result<()> {
    let last = [HELP_PART1, HELP_PART2, HELP_PART3].len() - 1;
    for (i, part) in [HELP_PART1, HELP_PART2, HELP_PART3].iter().enumerate() {
        let mut req = bot
            .send_message(msg.chat.id, *part)
            .parse_mode(ParseMode::Html);
        if i == last {
            req = req.reply_markup(help_keyboard());
        }
        req.await?;
    }
    Ok(())
}

fn help_keyboard() -> teloxide::types::InlineKeyboardMarkup {
    use teloxide::types::InlineKeyboardButton;
    teloxide::types::InlineKeyboardMarkup::new(vec![
        vec![InlineKeyboardButton::callback(
            "🎓 Interactive tutorial",
            "learn:step:0",
        )],
        vec![
            InlineKeyboardButton::callback("🧠 AI", "menu:ai"),
            InlineKeyboardButton::callback("📰 News", "menu:news"),
            InlineKeyboardButton::callback("📈 Trading", "menu:trading"),
        ],
        vec![InlineKeyboardButton::callback("🏠 Main menu", "menu")],
    ])
}

#[cfg(test)]
mod help_limit_tests {
    use super::*;

    #[test]
    fn help_parts_fit_in_one_telegram_message() {
        // Telegram measures the limit in UTF-16 code units (what `.len()` in JS
        // would count); anything over 4096 makes send_message reject the whole
        // message. Emoji (e.g. 🤖, ⚙️) are surrogate pairs, so count UTF-16.
        for (i, part) in [HELP_PART1, HELP_PART2, HELP_PART3].iter().enumerate() {
            let units = part.encode_utf16().count();
            assert!(
                units <= 4096,
                "help part {} is {units} UTF-16 units (> 4096) — split it further",
                i + 1
            );
        }
    }
}

async fn handle_price_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    config: Arc<Config>,
    args: String,
) -> anyhow::Result<()> {
    let user_id = msg.from().map(|u| u.id.0).unwrap_or(msg.chat.id.0 as u64);
    handlers::handle_price(bot, msg, user_id, store, cmc, config, args).await
}
async fn handle_long_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    sqlite: Arc<crate::db::SqliteStore>,
    config: Arc<Config>,
    args: String,
) -> anyhow::Result<()> {
    handlers::handle_long_cmd(bot, msg, store, cmc, sqlite, config, args).await
}

async fn handle_top_cmd(
    bot: Bot,
    msg: Message,
    cmc: Arc<CryptoClient>,
    config: Arc<Config>,
    args: String,
) -> anyhow::Result<()> {
    let user_id = msg.from().map(|u| u.id.0).unwrap_or(msg.chat.id.0 as u64);
    let limit = args.trim().parse().unwrap_or(10);
    handlers::handle_top(bot, msg, user_id, cmc, config, limit.to_string()).await
}
async fn handle_portfolio_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    config: Arc<Config>,
) -> anyhow::Result<()> {
    handlers::handle_portfolio(bot, msg, store, cmc, config).await
}
async fn handle_pnl_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    config: Arc<Config>,
) -> anyhow::Result<()> {
    handlers::handle_pnl_chart(bot, msg, store, cmc, config).await
}
async fn handle_distribution_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    config: Arc<Config>,
) -> anyhow::Result<()> {
    handlers::handle_portfolio_chart(bot, msg, store, cmc, config).await
}
async fn handle_add_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    config: Arc<Config>,
    args: String,
) -> anyhow::Result<()> {
    handlers::handle_add(bot, msg, store, cmc, config, args).await
}
async fn handle_move_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    config: Arc<Config>,
    args: String,
) -> anyhow::Result<()> {
    handlers::handle_move(bot, msg, store, config, args).await
}
async fn handle_correct_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    config: Arc<Config>,
    args: String,
) -> anyhow::Result<()> {
    handlers::handle_correct(bot, msg, store, config, args).await
}
async fn handle_adjust_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    config: Arc<Config>,
    args: String,
) -> anyhow::Result<()> {
    handlers::handle_adjust(bot, msg, store, config, args).await
}
async fn handle_invested_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    config: Arc<Config>,
    args: String,
) -> anyhow::Result<()> {
    handlers::handle_invested_cmd(bot, msg, store, config, args).await
}
async fn handle_backup_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    acl: Arc<AccessControl>,
) -> anyhow::Result<()> {
    handlers::handle_backup(bot, msg, store, acl).await
}
async fn handle_restore_cmd(bot: Bot, msg: Message) -> anyhow::Result<()> {
    bot.send_message(
        msg.chat.id,
        "📤 Send your `.json` or `.cgrp` backup file now\\.",
    )
    .parse_mode(ParseMode::MarkdownV2)
    .await?;
    Ok(())
}
async fn handle_advice_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    config: Arc<Config>,
) -> anyhow::Result<()> {
    handlers::portfolio::handle_advice(bot, msg, store, cmc, config).await
}
async fn handle_ai_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    config: Arc<Config>,
    args: String,
) -> anyhow::Result<()> {
    handlers::handle_ai_cmd(bot, msg, store, cmc, config, args).await
}

async fn handle_forecast_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    sqlite: Arc<crate::db::SqliteStore>,
    config: Arc<Config>,
    args: String,
) -> anyhow::Result<()> {
    handlers::handle_forecast_cmd(bot, msg, store, cmc, sqlite, config, args).await
}
async fn handle_dip_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    sqlite: Arc<crate::db::SqliteStore>,
    config: Arc<Config>,
    args: String,
) -> anyhow::Result<()> {
    handlers::handle_dip_cmd(bot, msg, store, cmc, sqlite, config, args).await
}
async fn handle_sniper_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    sqlite: Arc<crate::db::SqliteStore>,
    config: Arc<Config>,
    args: String,
) -> anyhow::Result<()> {
    handlers::handle_sniper_cmd(bot, msg, store, cmc, sqlite, config, args).await
}

async fn handle_bottom_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    sqlite: Arc<crate::db::SqliteStore>,
    config: Arc<Config>,
    args: String,
) -> anyhow::Result<()> {
    handlers::handle_bottom_cmd(bot, msg, store, cmc, sqlite, config, args).await
}
async fn handle_analyze_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    sqlite: Arc<crate::db::SqliteStore>,
    config: Arc<Config>,
    args: String,
) -> anyhow::Result<()> {
    handlers::handle_analyze_cmd(bot, msg, store, cmc, sqlite, config, args).await
}

async fn handle_ladder_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    sqlite: Arc<crate::db::SqliteStore>,
    config: Arc<Config>,
    args: String,
) -> anyhow::Result<()> {
    handlers::handle_ladder_cmd(bot, msg, store, cmc, sqlite, config, args).await
}

async fn handle_journal_cmd(
    bot: Bot,
    msg: Message,
    sqlite: Arc<crate::db::SqliteStore>,
    config: Arc<Config>,
    args: String,
) -> anyhow::Result<()> {
    handlers::handle_journal_cmd(bot, msg, sqlite, config, args).await
}

async fn handle_decide_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    sqlite: Arc<crate::db::SqliteStore>,
    config: Arc<Config>,
    args: String,
) -> anyhow::Result<()> {
    handlers::handle_decide_cmd(bot, msg, store, cmc, sqlite, config, args).await
}
async fn handle_patch_cmd_ep(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    config: Arc<Config>,
    patch_store: PatchStore,
    args: String,
) -> anyhow::Result<()> {
    handlers::handle_patch_cmd(bot, msg, store, cmc, config, patch_store, args).await
}
async fn handle_ask_cmd_ep(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    config: Arc<Config>,
    sqlite: Arc<crate::db::SqliteStore>,
    args: String,
) -> anyhow::Result<()> {
    handlers::handle_ask_cmd(bot, msg, store, cmc, config, sqlite, args).await
}
async fn handle_memo_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    sqlite: Arc<crate::db::SqliteStore>,
    args: String,
) -> anyhow::Result<()> {
    let user_id = msg.from().map(|u| u.id.0).unwrap_or(msg.chat.id.0 as u64);
    handlers::handle_memo_cmd(bot, msg, store, sqlite, user_id, args).await
}
async fn handle_thread_cmd_ep(
    bot: Bot,
    msg: Message,
    sqlite: Arc<crate::db::SqliteStore>,
    args: String,
) -> anyhow::Result<()> {
    let user_id = msg.from().map(|u| u.id.0).unwrap_or(msg.chat.id.0 as u64);
    handlers::handle_thread_cmd(bot, msg, sqlite, user_id, args).await
}
async fn handle_calendar_cmd_ep(bot: Bot, msg: Message, args: String) -> anyhow::Result<()> {
    handlers::handle_calendar_cmd(bot, msg, args).await
}
async fn handle_goal_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    sqlite: Arc<crate::db::SqliteStore>,
    args: String,
) -> anyhow::Result<()> {
    let user_id = msg.from().map(|u| u.id.0).unwrap_or(msg.chat.id.0 as u64);
    handlers::handle_goal_cmd(bot, msg, store, sqlite, user_id, args).await
}
async fn handle_plan_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    config: Arc<Config>,
    sqlite: Arc<crate::db::SqliteStore>,
    args: String,
) -> anyhow::Result<()> {
    let user_id = msg.from().map(|u| u.id.0).unwrap_or(msg.chat.id.0 as u64);
    handlers::handle_plan_cmd(bot, msg, store, cmc, config, sqlite, user_id, args).await
}
async fn handle_news_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    config: Arc<Config>,
    args: String,
) -> anyhow::Result<()> {
    handlers::handle_news_cmd(bot, msg, store, cmc, config, args).await
}
async fn handle_trade_cmd(
    bot: Bot,
    msg: Message,
    _store: Arc<Store>,
    _cmc: Arc<CryptoClient>,
    config: Arc<Config>,
    args: String,
) -> anyhow::Result<()> {
    handlers::handle_trade_cmd(bot, msg, config, args).await
}
async fn handle_tradetask_cmd(
    bot: Bot,
    msg: Message,
    _store: Arc<Store>,
    _cmc: Arc<CryptoClient>,
    config: Arc<Config>,
    args: String,
) -> anyhow::Result<()> {
    handlers::handle_tradetask_cmd(bot, msg, config, args).await
}

async fn handle_fng_cmd(
    bot: Bot,
    msg: Message,
    _store: Arc<Store>,
    cmc: Arc<CryptoClient>,
) -> anyhow::Result<()> {
    handlers::handle_fng_cmd(bot, msg, cmc).await
}
async fn handle_model_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    config: Arc<Config>,
    args: String,
) -> anyhow::Result<()> {
    handlers::handle_model_cmd(bot, msg, store, config, args).await
}
async fn handle_aihealth_cmd(
    bot: Bot,
    msg: Message,
    config: Arc<Config>,
    sqlite: Arc<crate::db::SqliteStore>,
) -> anyhow::Result<()> {
    handlers::handle_aihealth_cmd(bot, msg, config, sqlite).await
}
async fn handle_settings_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    config: Arc<Config>,
) -> anyhow::Result<()> {
    handlers::handle_settings(bot, msg, store, cmc, config).await
}

/// `/stats` as a plain text command — it was listed in `/help` but only the
/// inline button worked, so typing it produced "Unknown command". Reuses the
/// settings statistics cache.
async fn handle_stats_cmd(
    bot: Bot,
    msg: Message,
    config: Arc<Config>,
    sqlite: Arc<crate::db::SqliteStore>,
) -> anyhow::Result<()> {
    if !config.is_admin(msg.chat.id.0 as u64) {
        bot.send_message(msg.chat.id, "⛔ Unauthorized").await?;
        return Ok(());
    }
    let cached = handlers::settings::STATS_CACHE
        .get_or_init(|| std::sync::RwLock::new(String::new()))
        .read()
        .map(|s| s.clone())
        .unwrap_or_default();
    let text = if cached.trim().is_empty() {
        handlers::settings::update_stats_cache(&sqlite).await;
        handlers::settings::STATS_CACHE
            .get_or_init(|| std::sync::RwLock::new(String::new()))
            .read()
            .map(|s| s.clone())
            .unwrap_or_default()
    } else {
        cached
    };
    let text = if text.trim().is_empty() {
        "⏳ Statistics are still loading. Try again in a moment or open /settings → 📊 Stats."
            .to_string()
    } else {
        text
    };
    bot.send_message(msg.chat.id, text)
        .parse_mode(ParseMode::Html)
        .await?;
    Ok(())
}
async fn handle_watchlist_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    config: Arc<Config>,
    args: String,
) -> anyhow::Result<()> {
    handlers::handle_watchlist(bot, msg, store, config, args).await
}
async fn handle_convert_cmd(
    bot: Bot,
    msg: Message,
    cmc: Arc<CryptoClient>,
    config: Arc<Config>,
    args: String,
) -> anyhow::Result<()> {
    handlers::handle_convert(bot, msg, cmc, config, args).await
}
async fn handle_cancel(bot: Bot, msg: Message, dialogue: MyDialogue) -> anyhow::Result<()> {
    dialogue.exit().await?;
    bot.send_message(msg.chat.id, "❌ Cancelled")
        .reply_markup(keyboards::main_menu())
        .await?;
    Ok(())
}

/// Name of a dialogue state, without its payload (payloads may contain the
/// whole portfolio snapshot, which must not end up in logs or in a chat).
fn state_name(state: &State) -> &'static str {
    match state {
        State::Idle => "Idle",
        State::AlertStep1 => "AlertStep1",
        State::AlertStep2 { .. } => "AlertStep2",
        State::AlertStep3 { .. } => "AlertStep3",
        State::TransferStep1 { .. } => "TransferStep1",
        State::TransferStep2 { .. } => "TransferStep2",
        State::TransferStep3 { .. } => "TransferStep3",
        State::WalletStep1 => "WalletStep1",
        State::WalletStep2 { .. } => "WalletStep2",
        State::AwaitingRestoreConfirm { .. } => "AwaitingRestoreConfirm",
        State::CorrectingPurchase { .. } => "CorrectingPurchase",
        State::CorrectingHolding { .. } => "CorrectingHolding",
        State::AiWizard => "AiWizard",
    }
}

/// Reached only when a text message matches none of the wizard states that have
/// a branch (`TransferStep*`, `AwaitingRestoreConfirm`, `Correcting*` have none).
/// Instead of swallowing the message — which looks exactly like a dead bot — we
/// log the state, drop it and tell the user to retry.
async fn handle_stuck_state(bot: Bot, msg: Message, dialogue: MyDialogue) -> anyhow::Result<()> {
    let state = dialogue.get().await.ok().flatten();
    let name = state.as_ref().map(state_name).unwrap_or("none");
    tracing::warn!("text in a dialogue state without a branch: {name} — dialogue reset");
    dialogue.exit().await?;
    bot.send_message(
        msg.chat.id,
        format!(
            "⚠️ Your previous dialog step ({name}) was not continued by this build — \
             I reset it instead of ignoring you. Please repeat the command."
        ),
    )
    .await?;
    Ok(())
}

/// Build identity stamped by `build.rs` (hash + build time, two lines).
const BUILD_INFO: &str = include_str!(concat!(env!("OUT_DIR"), "/build_info.txt"));

/// Short hash of the running build (git commit, or a source digest when the
/// binary was built without `.git`).
pub fn build_hash() -> &'static str {
    BUILD_INFO
        .lines()
        .next()
        .map(str::trim)
        .filter(|hash| !hash.is_empty())
        .unwrap_or("unknown")
}

/// When this binary was compiled, if the build script recorded it.
pub fn build_timestamp() -> Option<chrono::DateTime<chrono::Utc>> {
    use chrono::TimeZone;
    let secs: i64 = BUILD_INFO.lines().nth(1)?.trim().parse().ok()?;
    chrono::Utc.timestamp_opt(secs, 0).single()
}

/// Single-line build identity, shared by `/ver` and `cryptograph version`.
pub fn build_summary() -> String {
    let built = build_timestamp()
        .map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| "unknown".to_string());
    format!(
        "v{} · build {} · built {}",
        env!("CARGO_PKG_VERSION"),
        build_hash(),
        built
    )
}

async fn handle_ver(bot: Bot, msg: Message) -> anyhow::Result<()> {
    let built = build_timestamp()
        .map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let text = format!(
        "🤖 <b>Cryptograph</b> <code>v{}</code>\nBuild hash: <code>{}</code>\nBuilt: {}",
        env!("CARGO_PKG_VERSION"),
        build_hash(),
        built
    );
    bot.send_message(msg.chat.id, text)
        .parse_mode(ParseMode::Html)
        .reply_markup(keyboards::main_menu())
        .await?;
    Ok(())
}

/// `/reset` — admin-only: wipe non-critical data (news summaries, macro cache,
/// price milestones, model health, stats, quote meta, local history) while
/// KEEPING portfolios, wallets, goals, memos and the paid-usage budget.
async fn handle_reset_cmd(
    bot: Bot,
    msg: Message,
    acl: Arc<AccessControl>,
    sqlite: Arc<crate::db::SqliteStore>,
) -> anyhow::Result<()> {
    let user_id = msg.chat.id.0 as u64;
    if !acl.is_allowed(user_id) {
        bot.send_message(msg.chat.id, "⛔ Unauthorized").await?;
        return Ok(());
    }
    match sqlite.wipe_knowledge() {
        Ok(n) => {
            // Drain in-memory metric counters so pending deltas don't get
            // re-flushed into the freshly wiped tables on the next 5-min tick.
            crate::crypto::ai::metrics::take_deltas();
            crate::crypto::ai::metrics::take_search_deltas();
            crate::bot::handlers::settings::update_stats_cache(&sqlite).await;
            bot.send_message(
                msg.chat.id,
                format!(
                    "🧹 *Knowledge base reset:* `{n}` rows removed from cache/stat tables\\.\n\
                     ✅ Kept: portfolio, wallets, goals, memos, paid\\-usage budget\\.",
                ),
            )
            .parse_mode(ParseMode::MarkdownV2)
            .await?;
        }
        Err(e) => {
            bot.send_message(msg.chat.id, format!("❌ Reset failed: {e}"))
                .await?;
        }
    }
    Ok(())
}

async fn handle_alert_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    config: Arc<Config>,
    args: String,
) -> anyhow::Result<()> {
    let parts: Vec<&str> = args.splitn(2, ' ').collect();
    match parts.as_slice() {
        ["list"] | [] => handlers::handle_alert_list(bot, msg, store, config).await,
        ["reset" | "default" | "restore_defaults"] => {
            handlers::handle_alert_reset(bot, msg, store, config).await
        }
        ["add", rest] => {
            handlers::handle_alert_add_cmd(bot, msg, store, config, cmc, rest.to_string()).await
        }
        ["del", id] | ["delete", id] => {
            let id = id.trim_start_matches('#').parse().unwrap_or(0);
            handlers::handle_alert_delete(bot, msg, store, config, id).await
        }
        _ => handlers::handle_alert_list(bot, msg, store, config).await,
    }
}

async fn handle_alerts_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    config: Arc<Config>,
) -> anyhow::Result<()> {
    handlers::handle_alert_list(bot, msg, store, config).await
}

async fn handle_wallet_cmd(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    config: Arc<Config>,
    blockchain: Arc<BlockchainClient>,
    args: String,
) -> anyhow::Result<()> {
    let parts: Vec<&str> = args.splitn(2, ' ').collect();
    match parts.as_slice() {
        ["add", rest] => {
            handlers::handle_wallet_add(bot, msg, store, config, rest.to_string()).await
        }
        ["list"] | [] => handlers::handle_wallet_list(bot, msg, store, config).await,
        ["refresh"] => {
            handlers::handle_wallet_refresh(bot, msg, store, config, blockchain, None).await
        }
        ["del" | "delete", id] => {
            let id = id.trim_start_matches('#').parse().unwrap_or(0);
            handlers::handle_wallet_delete(bot, msg, store, config, id).await
        }
        _ => handlers::handle_wallet_list(bot, msg, store, config).await,
    }
}

// ── Callback query handler ─────────────────────────────────────────────────────

/// Plan dashboard callbacks (`/plan` menu buttons) — kept separate from
/// [`handle_callback`] so it stays within the injectable dependency count.
async fn handle_plan_cb(
    bot: Bot,
    q: CallbackQuery,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    config: Arc<Config>,
    sqlite: Arc<crate::db::SqliteStore>,
) -> anyhow::Result<()> {
    let _ = bot.answer_callback_query(&q.id).await;
    let data = match q.data {
        Some(d) => d,
        None => return Ok(()),
    };
    let msg = match q.message {
        Some(m) => m,
        None => return Ok(()),
    };
    let user_id = q.from.id.0;
    use keyboards::cb;
    match data.as_str() {
        cb::PLAN => {
            bot.send_message(
                msg.chat.id,
                "🎯 <b>Plan dashboard</b>\n\n\
                 • <b>Goals</b> — proactive goals with progress & AI reasoning\n\
                 • <b>Memos</b> — AI memory notes\n\
                 • <b>Plan Status</b> — full timeline of every goal\n\
                 • <b>AI Check</b> — ask the AI right now about the state of your plan\n\
                 • <b>Help</b> — full command reference",
            )
            .parse_mode(ParseMode::Html)
            .reply_markup(keyboards::plan_menu())
            .await?;
        }
        cb::PLAN_GOALS => {
            handlers::handle_goal_cmd(bot, msg, store, sqlite, user_id, "list".into()).await?
        }
        cb::PLAN_MEMOS => {
            handlers::handle_memo_cmd(bot, msg, store, sqlite, user_id, "list".into()).await?
        }
        cb::PLAN_STATUS => {
            handlers::handle_plan_cmd(
                bot,
                msg,
                store,
                cmc,
                config,
                sqlite,
                user_id,
                "status".into(),
            )
            .await?
        }
        cb::PLAN_CHECK => {
            handlers::handle_plan_cmd(
                bot,
                msg,
                store,
                cmc,
                config,
                sqlite,
                user_id,
                "check".into(),
            )
            .await?
        }
        cb::PLAN_HELP => {
            handle_help(bot, msg).await?;
        }
        // User confirmed an AI proposal to deactivate a goal. The AI can only
        // *propose*; deactivation happens exclusively here, on user action.
        d if d.starts_with("goal:confirm:") => {
            let goal_id: u64 = d
                .strip_prefix("goal:confirm:")
                .unwrap_or("0")
                .parse()
                .unwrap_or(0);
            let found = store.write(user_id, |p| {
                if let Some(g) = p.goals.iter_mut().find(|g| g.id == goal_id) {
                    g.active = false;
                    // Clear the stale temporal summary so a deactivated goal can
                    // never resurface an outdated "market is bullish" verdict.
                    g.ai_summary = None;
                    g.ai_summary_at = None;
                    g.push_progress_note(
                        chrono::Utc::now(),
                        "user confirmed deactivation (AI proposal)",
                    );
                    true
                } else {
                    false
                }
            });
            if found {
                crate::bot::handlers::memo_goal::persist_goals(&store, &sqlite, user_id).await;
                bot.send_message(
                    msg.chat.id,
                    format!("⏸ Goal #{} deactivated (you confirmed).", goal_id),
                )
                .await?;
            } else {
                bot.send_message(msg.chat.id, format!("❌ Goal #{} not found.", goal_id))
                    .await?;
            }
        }
        // User declined the AI proposal — the goal stays active, and the
        // cooldown is reset so the AI doesn't re-propose it next scan.
        d if d.starts_with("goal:keep:") => {
            let goal_id: u64 = d
                .strip_prefix("goal:keep:")
                .unwrap_or("0")
                .parse()
                .unwrap_or(0);
            let found = store.write(user_id, |p| {
                if let Some(g) = p.goals.iter_mut().find(|g| g.id == goal_id) {
                    g.push_progress_note(
                        chrono::Utc::now(),
                        "user chose to KEEP this goal active (AI proposal declined)",
                    );
                    g.last_alert_at = Some(chrono::Utc::now());
                    g.last_declined_at = Some(chrono::Utc::now());
                    // Permanent: never propose cancelling this goal again.
                    g.ignore_ai_cancel = true;
                    true
                } else {
                    false
                }
            });
            if found {
                crate::bot::handlers::memo_goal::persist_goals(&store, &sqlite, user_id).await;
                bot.send_message(msg.chat.id, format!("🔒 Goal #{} stays active.", goal_id))
                    .await?;
            } else {
                bot.send_message(msg.chat.id, format!("❌ Goal #{} not found.", goal_id))
                    .await?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Forecast callbacks (`fc:ai:SYM`, `fc:fx:SYM`) — separate from
/// [`handle_callback`] because the handler needs `sqlite` for the history.
async fn handle_forecast_cb(
    bot: Bot,
    q: CallbackQuery,
    cmc: Arc<CryptoClient>,
    config: Arc<Config>,
    sqlite: Arc<crate::db::SqliteStore>,
    store: Arc<Store>,
) -> anyhow::Result<()> {
    handlers::handle_forecast_callback(bot, q, cmc, sqlite, config, store).await
}

/// Dip callbacks (`dip:ai:SYM`, `dip:fx:SYM`) — needs `store` (average entry)
/// and `sqlite` (history), so it cannot live inside [`handle_callback`].
async fn handle_dip_cb(
    bot: Bot,
    q: CallbackQuery,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    config: Arc<Config>,
    sqlite: Arc<crate::db::SqliteStore>,
) -> anyhow::Result<()> {
    handlers::handle_dip_callback(bot, q, store, cmc, sqlite, config).await
}

/// Sniper callbacks (`snp:cmd:SYM`, `snp:ai:SYM`, `snp:fx:SYM`).
async fn handle_sniper_cb(
    bot: Bot,
    q: CallbackQuery,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    config: Arc<Config>,
    sqlite: Arc<crate::db::SqliteStore>,
) -> anyhow::Result<()> {
    handlers::handle_sniper_callback(bot, q, store, cmc, sqlite, config).await
}

/// Bottom-radar callbacks (`btm:ai:SYM`, `btm:fx:SYM`).
async fn handle_bottom_cb(
    bot: Bot,
    q: CallbackQuery,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    config: Arc<Config>,
    sqlite: Arc<crate::db::SqliteStore>,
) -> anyhow::Result<()> {
    handlers::handle_bottom_callback(bot, q, store, cmc, sqlite, config).await
}

/// Merged `/analyze` callbacks (`ana:ai:SYM`, `ana:fx:SYM`).
async fn handle_analyze_cb(
    bot: Bot,
    q: CallbackQuery,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    config: Arc<Config>,
    sqlite: Arc<crate::db::SqliteStore>,
) -> anyhow::Result<()> {
    handlers::handle_analyze_callback(bot, q, store, cmc, sqlite, config).await
}

/// `/ladder` callbacks (`lad:<op>:...`).
async fn handle_ladder_cb(
    bot: Bot,
    q: CallbackQuery,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    config: Arc<Config>,
    sqlite: Arc<crate::db::SqliteStore>,
) -> anyhow::Result<()> {
    handlers::handle_ladder_callback(bot, q, store, cmc, sqlite, config).await
}

async fn handle_callback(
    bot: Bot,
    q: CallbackQuery,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    blockchain: Arc<BlockchainClient>,
    acl: Arc<AccessControl>,
    config: Arc<Config>,
    patch_store: PatchStore,
    dialogue: MyDialogue,
) -> anyhow::Result<()> {
    tracing::debug!("handle_callback: user_id={}, data={:?}", q.from.id, q.data);

    // answer_callback_query — best-effort, don't crash if it fails
    let _ = bot.answer_callback_query(&q.id).await;

    let user_id = q.from.id.0;
    let data = match q.data {
        Some(d) => d,
        None => return Ok(()),
    };
    let msg = match q.message {
        Some(m) => m,
        None => return Ok(()),
    };
    let chat_id = msg.chat.id;
    let bot_notify = bot.clone();

    use keyboards::cb;
    let res: anyhow::Result<()> = async {
        match data.as_str() {
            cb::PRICE => handlers::handle_price(bot.clone(), msg.clone(), user_id, store.clone(), cmc.clone(), config.clone(), String::new()).await?,
            cb::TOP10 => handlers::handle_top(bot.clone(), msg.clone(), user_id, cmc.clone(), config.clone(), "10".into()).await?,
            cb::TOP20 => handlers::handle_top(bot.clone(), msg.clone(), user_id, cmc.clone(), config.clone(), "20".into()).await?,
            cb::TOP50 => handlers::handle_top(bot.clone(), msg.clone(), user_id, cmc.clone(), config.clone(), "50".into()).await?,
            cb::PORTFOLIO => handlers::handle_portfolio(bot.clone(), msg.clone(), store.clone(), cmc.clone(), config.clone()).await?,
            cb::AI_PORTFOLIO => handlers::handle_ai_portfolio_callback(bot.clone(), msg.clone(), cmc.clone(), config.clone(), store.clone()).await?,
            cb::PORTFOLIO_CHART => handlers::handle_portfolio_chart(bot.clone(), msg.clone(), store.clone(), cmc.clone(), config.clone()).await?,
            cb::PURCHASE_HISTORY => handlers::handle_purchase_history(bot.clone(), msg.clone(), store.clone(), config.clone()).await?,
            cb::PNL => handlers::handle_pnl_chart(bot.clone(), msg.clone(), store.clone(), cmc.clone(), config.clone()).await?,
            cb::PNL_CHART => handlers::handle_pnl_chart(bot.clone(), msg.clone(), store.clone(), cmc.clone(), config.clone()).await?,
            cb::DISTRIBUTION => handlers::handle_portfolio_chart(bot.clone(), msg.clone(), store.clone(), cmc.clone(), config.clone()).await?,
            cb::TRANSFERS => {
                let user_id = msg.chat.id.0 as u64;
                let list = store.read(user_id, |p| {
                    p.transfers.iter().map(|t| {
                        format!("• {}: {:.4} {} -> wallet #{}", t.date.format("%d.%m"), t.amount_sent, t.symbol, t.to_wallet_id.unwrap_or(0))
                    }).collect::<Vec<_>>().join("\n")
                });
                let reply = if list.is_empty() { "📋 No transfers recorded\\.".to_string() } else { format!("📋 *Transfer History*:\n\n{}", crate::format::esc(&list)) };
                bot.send_message(msg.chat.id, reply).parse_mode(ParseMode::MarkdownV2).await?;
            }
            cb::REFRESH => {
                handlers::handle_portfolio(bot.clone(), msg.clone(), store.clone(), cmc.clone(), config.clone()).await?;
            }
            "top:chart" => handlers::price::handle_top_chart(bot.clone(), msg.clone(), user_id, cmc.clone(), config.clone(), 10).await?,
            cb::ALERTS => handlers::handle_alert_list(bot.clone(), msg.clone(), store.clone(), config.clone()).await?,
            cb::ALERT_ADD => {
                dialogue.update(State::AlertStep1).await.map_err(|e| anyhow::anyhow!(e))?;
                bot.send_message(msg.chat.id,
                    "🔔 *Alert Wizard* \\(Step 1 of 3\\)\n\n\
                     Enter the cryptocurrency symbol \\(e\\.g\\. `BTC`, `ETH`, `SOL`\\):")
                    .parse_mode(ParseMode::MarkdownV2)
                    .reply_markup(keyboards::cancel_only())
                    .await?;
            }
            cb::BACKUP => handlers::handle_backup(bot.clone(), msg.clone(), store.clone(), acl.clone()).await?,
            cb::WALLETS => handlers::handle_wallet_list(bot.clone(), msg.clone(), store.clone(), config.clone()).await?,
            cb::WALLET_ADD => {
                dialogue.update(State::WalletStep1).await.map_err(|e| anyhow::anyhow!(e))?;
                bot.send_message(msg.chat.id,
                    "👛 *Wallet Wizard* \\(Step 1 of 2\\)\n\n\
                     Select the type of wallet you want to add:")
                    .parse_mode(ParseMode::MarkdownV2)
                    .reply_markup(keyboards::wallet_kind_picker())
                    .await?;
            }
            cb::SETTINGS => handlers::handle_settings(bot.clone(), msg.clone(), store.clone(), cmc.clone(), config.clone()).await?,
            cb::CONVERT => {
                bot.send_message(msg.chat.id,
                    "💱 *Currency Converter*\n\n\
                     Please use the `/convert` command with arguments\\.\n\
                     *Format*: `/convert AMOUNT FROM TO`\n\
                     *Example*: `/convert 100 BYN BTC`")
                    .parse_mode(ParseMode::MarkdownV2)
                    .await?;
            }
            _ if data.starts_with("alert:del:") => {
                let id = data["alert:del:".len()..].parse().unwrap_or(0);
                handlers::handle_alert_delete(bot.clone(), msg.clone(), store.clone(), config.clone(), id).await?;
            }
            _ if data.starts_with("alert:toggle:") => {
                let id = data["alert:toggle:".len()..].parse().unwrap_or(0);
                handlers::handle_alert_toggle(bot.clone(), msg.clone(), store.clone(), config.clone(), id).await?;
            }
            _ if data.starts_with("wallet:del:") => {
                let id = data["wallet:del:".len()..].parse().unwrap_or(0);
                handlers::handle_wallet_delete(bot.clone(), msg.clone(), store.clone(), config.clone(), id).await?;
            }
            _ if data.starts_with("wallet:refresh:") => {
                let id = data["wallet:refresh:".len()..].parse().ok();
                handlers::handle_wallet_refresh(bot.clone(), msg.clone(), store.clone(), config.clone(), blockchain.clone(), id).await?;
            }
            _ if data.starts_with("alert:cond:") => {
                let cond_str = data.strip_prefix("alert:cond:").unwrap();
                let condition = match cond_str {
                    "below" => AlertCondition::PriceBelow,
                    "above" => AlertCondition::PriceAbove,
                    "drop" => AlertCondition::DropPercent,
                    "rise" => AlertCondition::RisePercent,
                    _ => return Ok(()),
                };
                if let Some(State::AlertStep2 { symbol, .. }) = dialogue.get().await.map_err(|e| anyhow::anyhow!(e))? {
                    if condition == AlertCondition::DropPercent || condition == AlertCondition::RisePercent {
                        dialogue.update(State::AlertStep2 { symbol: symbol.clone(), condition }).await.map_err(|e| anyhow::anyhow!(e))?;
                        bot.send_message(msg.chat.id,
                            "🔔 *Alert Wizard* \\(Step 2 of 3\\)\n\n\
                             Select the comparison time period:")
                            .parse_mode(ParseMode::MarkdownV2)
                            .reply_markup(keyboards::alert_period_picker())
                            .await?;
                    } else {
                        dialogue.update(State::AlertStep3 { symbol: symbol.clone(), condition, threshold: 0.0, period: None }).await.map_err(|e| anyhow::anyhow!(e))?;
                        bot.send_message(msg.chat.id,
                            "🔔 *Alert Wizard* \\(Step 3 of 3\\)\n\n\
                             Enter the threshold price in USD \\(e\\.g\\. `150000`, `2500`\\):")
                            .parse_mode(ParseMode::MarkdownV2)
                            .reply_markup(keyboards::cancel_only())
                            .await?;
                    }
                }
            }
            _ if data.starts_with("alert:period:") => {
                let p_str = data.strip_prefix("alert:period:").unwrap();
                let period = match p_str {
                    "1h" => Some(Period::OneHour),
                    "4h" => Some(Period::FourHours),
                    "24h" => Some(Period::OneDay),
                    "7d" => Some(Period::SevenDays),
                    "30d" => Some(Period::ThirtyDays),
                    "90d" => Some(Period::NinetyDays),
                    _ => None,
                };
                if let Some(State::AlertStep2 { symbol, condition }) = dialogue.get().await.map_err(|e| anyhow::anyhow!(e))? {
                    dialogue.update(State::AlertStep3 { symbol: symbol.clone(), condition, threshold: 0.0, period }).await.map_err(|e| anyhow::anyhow!(e))?;
                    bot.send_message(msg.chat.id,
                        "🔔 *Alert Wizard* \\(Step 3 of 3\\)\n\n\
                         Enter the threshold percentage change \\(e\\.g\\. `5`, `10` for 10%\\):\n\n\
                         _Do not enter the minus or percent signs, just the number\\._")
                        .parse_mode(ParseMode::MarkdownV2)
                        .reply_markup(keyboards::cancel_only())
                        .await?;
                }
            }
            _ if data.starts_with("wallet:kind:") => {
                use crate::models::WalletKind;
                let kind_str = data.strip_prefix("wallet:kind:").unwrap();
                let kind = match kind_str {
                    "cold" => WalletKind::Cold,
                    "hot" => WalletKind::Hot,
                    "exchange" => WalletKind::Exchange,
                    _ => return Ok(()),
                };
                if let Some(State::WalletStep1) = dialogue.get().await.map_err(|e| anyhow::anyhow!(e))? {
                    dialogue.update(State::WalletStep2 { name: String::new(), kind }).await.map_err(|e| anyhow::anyhow!(e))?;
                    bot.send_message(msg.chat.id,
                        "👛 *Wallet Wizard* \\(Step 2 of 2\\)\n\n\
                         Enter the wallet name and optionally blockchain symbol/address separated by spaces\\.\n\n\
                         *Format options*:\n\
                         • `Name` \\(simple non\\-monitored\\)\n\
                         • `Name SYM ADDRESS` \\(auto\\-monitored\\, e\\.g\\. `MyLedger BTC bc1q...`\\)")
                        .parse_mode(ParseMode::MarkdownV2)
                        .reply_markup(keyboards::cancel_only())
                        .await?;
                }
            }
            cb::CANCEL => {
                dialogue.exit().await.map_err(|e| anyhow::anyhow!(e))?;
                bot.send_message(msg.chat.id, "❌ Cancelled")
                    .reply_markup(keyboards::main_menu()).await?;
            }
            "menu" => {
                bot.send_message(msg.chat.id, "🏠 Main menu")
                    .reply_markup(keyboards::main_menu()).await?;
            }
            d if d.starts_with("chart:") => {
                let parts: Vec<&str> = d.split(':').collect();
                if parts.len() == 3 {
                    let symbol = parts[1];
                    let period = parts[2];
                    let has_photo = msg.photo().is_some();
                    match cmc.get_history(symbol, period).await {
                        Ok(points) => {
                            match crate::crypto::charts::ChartRenderer::historical_price_chart(symbol, &points, period).await {
                                Ok(chart_bytes) => {
                                    let input_file = teloxide::types::InputFile::memory(chart_bytes);
                                    if has_photo {
                                        let media = teloxide::types::InputMedia::Photo(teloxide::types::InputMediaPhoto::new(input_file));
                                        bot.edit_message_media(msg.chat.id, msg.id, media)
                                            .reply_markup(keyboards::chart_period_menu(symbol, period))
                                            .await?;
                                    } else {
                                        bot.send_photo(msg.chat.id, input_file)
                                            .reply_markup(keyboards::chart_period_menu(symbol, period))
                                            .await?;
                                    }
                                }
                                Err(e) => {
                                    tracing::warn!("chart render failed for {symbol} {period}: {e}");
                                    bot.send_message(
                                        msg.chat.id,
                                        format!("⚠️ Couldn't render the {symbol} chart right now. Try another period in a minute."),
                                    )
                                    .await?;
                                }
                            }
                        }
                        Err(e) => {
                            tracing::warn!("history fetch failed for {symbol} {period}: {e}");
                            bot.send_message(
                                msg.chat.id,
                                format!("⚠️ No price history for {symbol} right now — try again in a minute."),
                            )
                            .await?;
                        }
                    }
                }
            }
            d if d.starts_with("ai_analysis:") => {
                let parts: Vec<&str> = d.split(':').collect();
                if parts.len() == 3 {
                    let symbol = parts[1].to_string();
                    let period = parts[2].to_string();
                    handlers::handle_ai_callback(bot.clone(), msg.chat.id, symbol, period, cmc.clone(), config.clone(), store.clone()).await?;
                }
            }
            "menu:ai" => {
                dialogue.update(State::AiWizard).await.map_err(|e| anyhow::anyhow!(e))?;
                bot.send_message(msg.chat.id,
                    "🧠 *AI Market Analyzer*\n\n\
                     Select a coin below, or type any coin symbol \\(e\\.g\\. `SOL`, `ADA`\\) directly in the chat:")
                    .parse_mode(ParseMode::MarkdownV2)
                    .reply_markup(keyboards::ai_coin_picker())
                    .await?;
            }
            "menu:news" => {
                bot.send_message(msg.chat.id,
                    "📰 *Crypto News Feed*\n\n\
                     Select a coin below to see recent news, or type `/news SYM` \\(e\\.g\\. `/news ADA`\\) for any other coin:")
                    .parse_mode(ParseMode::MarkdownV2)
                    .reply_markup(keyboards::news_coin_picker())
                    .await?;
            }
            "menu:trading" => {
                bot.send_message(msg.chat.id,
                    mdv2::prepare(
                        "📈 *Trading Toolkit*\n\n\
                         Pick a coin for a full read — forecast, dip zones, sniper traps, bottom radar, \
                         AI analysis and news — or open the whole\\-book views:"))
                    .parse_mode(ParseMode::MarkdownV2)
                    .reply_markup(keyboards::trading_coin_picker())
                    .await?;
            }
            "trade:decide" => {
                let Some(sqlite) = cmc.sqlite() else {
                    bot.send_message(msg.chat.id, "⚠️ Decision board needs the local database, which isn't available right now.").await?;
                    return Ok(());
                };
                handlers::handle_decide_cmd(
                    bot.clone(),
                    msg.clone(),
                    store.clone(),
                    cmc.clone(),
                    sqlite,
                    config.clone(),
                    String::new(),
                )
                .await?;
            }
            "trade:ladder" => {
                // A callback's `message` is the bot's own message, so its `from`
                // is the bot — pass the real user from the callback instead.
                handlers::handle_ladder_menu(
                    bot.clone(),
                    msg.chat.id,
                    store.clone(),
                    user_id,
                    config.clone(),
                )
                .await?;
            }
            d if d.starts_with("trade:coin:") => {
                let symbol = d.strip_prefix("trade:coin:").unwrap().to_string();
                bot.send_message(
                    msg.chat.id,
                    format!("📈 *{} trading view*\n\nPick a report below:", crate::format::esc(&symbol)),
                )
                .parse_mode(ParseMode::MarkdownV2)
                .reply_markup(keyboards::trading_actions(&symbol))
                .await?;
            }
            d if d.starts_with("ai_select:") => {
                let symbol = d.strip_prefix("ai_select:").unwrap().to_string();
                dialogue.exit().await.map_err(|e| anyhow::anyhow!(e))?;
                handlers::handle_ai_callback(bot.clone(), msg.chat.id, symbol, "7d".to_string(), cmc.clone(), config.clone(), store.clone()).await?;
            }
            d if d.starts_with("news_select:") => {
                let symbol = d.strip_prefix("news_select:").unwrap().to_string();
                handlers::handle_news_callback(
                    bot.clone(),
                    msg.chat.id,
                    symbol,
                    store.clone(),
                    cmc.clone(),
                    config.clone(),
                )
                .await?;
            }
            d if d.starts_with("patch:confirm:") => {
                let token = d.strip_prefix("patch:confirm:").unwrap_or("");
                handlers::handle_patch_confirm(bot.clone(), msg.chat.id, user_id, token, store.clone(), patch_store.clone()).await?;
            }
            d if d.starts_with("patch:cancel:") => {
                let token = d.strip_prefix("patch:cancel:").unwrap_or("");
                handlers::handle_patch_cancel(bot.clone(), msg.chat.id, token, patch_store.clone()).await?;
            }
            _ => {}
        }
        Ok(())
    }.await;

    fn is_ignorable_telegram_error(err: &anyhow::Error) -> bool {
        let err_str = err.to_string();
        err_str.contains("message is not modified")
            || err_str.contains("canceled by new editMessageMedia request")
    }

    match &res {
        Ok(_) => {}
        Err(e) => {
            if !is_ignorable_telegram_error(e) {
                tracing::error!("Callback handler error (user={}): {:?}", user_id, e);
                let _ = bot_notify
                    .send_message(chat_id, format!("⚠️ An error occurred: {e}"))
                    .await;
            } else {
                tracing::info!(
                    "Ignored harmless Telegram callback error (user={}): {}",
                    user_id,
                    e
                );
            }
        }
    }

    // Always return Ok — never let handler errors kill the dispatcher
    Ok(())
}

async fn handle_settings_cb(
    bot: Bot,
    q: CallbackQuery,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    config: Arc<Config>,
    sqlite: Arc<crate::db::SqliteStore>,
) -> anyhow::Result<()> {
    let _ = bot.answer_callback_query(&q.id).await;
    let data = match q.data {
        Some(d) => d,
        None => return Ok(()),
    };
    let msg = match q.message {
        Some(m) => m,
        None => return Ok(()),
    };
    let user_id = q.from.id.0;

    if data == "settings:watchlist" {
        bot.send_message(
            msg.chat.id,
            "Use `/watchlist add BTC` or `/watchlist remove BTC` to edit watchlist\\.",
        )
        .parse_mode(ParseMode::MarkdownV2)
        .await?;
    } else {
        handlers::settings::handle_setting_toggle(
            bot, msg, user_id, store, cmc, config, sqlite, &data,
        )
        .await?;
    }
    Ok(())
}

// ── Document handler ──────────────────────────────────────────────────────────

async fn handle_document(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    acl: Arc<AccessControl>,
) -> anyhow::Result<()> {
    handlers::handle_restore_document(bot, msg, store, acl).await
}

// ── Free-text NLP handler ─────────────────────────────────────────────────────

async fn handle_text(
    bot: Bot,
    msg: Message,
    store: Arc<Store>,
    cmc: Arc<CryptoClient>,
    acl: Arc<AccessControl>,
    config: Arc<Config>,
    sqlite: Arc<crate::db::SqliteStore>,
) -> anyhow::Result<()> {
    // Check for message replies or forwards for /restore command
    let text = msg.text().unwrap_or("");
    let is_restore_cmd = text.trim() == "/restore";

    // 1. Check if the message is a reply containing a document, or the user sent /restore as a reply to a document
    if let Some(reply) = msg.reply_to_message() {
        if let Some(doc) = reply.document() {
            if is_restore_cmd
                || reply.caption().unwrap_or("").contains("backup")
                || doc
                    .file_name
                    .as_ref()
                    .map(|f| f.ends_with(".json") || f.ends_with(".cgrp"))
                    .unwrap_or(false)
            {
                let file = bot.get_file(&doc.file.id).await?;
                let mut buf = Vec::new();
                bot.download_file(&file.path, &mut buf).await?;
                let user_id = msg.chat.id.0 as u64;
                match store.decode_backup(&buf) {
                    Ok(portfolio) => {
                        let info = format!(
                            "📦 *Backup loaded from reply document:*\n\
                             {} purchases  \\|  {} wallets\n\
                             {} alerts  \\|  {} transfers\n\n\
                             ✅ Portfolio restored\\.",
                            portfolio.purchases.len(),
                            portfolio.wallets.len(),
                            portfolio.alerts.len(),
                            portfolio.transfers.len(),
                        );
                        store.restore(user_id, portfolio);
                        bot.send_message(msg.chat.id, info)
                            .parse_mode(ParseMode::MarkdownV2)
                            .await?;
                        handlers::backup::auto_backup_plain(&bot, &store, user_id).await;
                        return Ok(());
                    }
                    Err(e) => {
                        bot.send_message(
                            msg.chat.id,
                            format!("❌ Invalid backup in replied file: {e}"),
                        )
                        .await?;
                        return Ok(());
                    }
                }
            }
        }
    }

    // Determine target text content: use text of the replied message if /restore is sent as a reply
    let target_text = if is_restore_cmd {
        if let Some(reply) = msg.reply_to_message() {
            reply.text().unwrap_or(text)
        } else {
            text
        }
    } else {
        text
    };

    if target_text.starts_with("backup")
        || target_text.contains("```")
        || (target_text.trim().starts_with('{') && target_text.trim().ends_with('}'))
    {
        let json_content = if let Some(start_idx) = target_text.find("```") {
            let rest = &target_text[start_idx + 3..];
            if let Some(end_idx) = rest.find("```") {
                rest[..end_idx].trim().to_string()
            } else {
                target_text.to_string()
            }
        } else {
            target_text.trim().to_string()
        };

        if !json_content.is_empty() {
            let user_id = msg.chat.id.0 as u64;
            match store.decode_backup(json_content.as_bytes()) {
                Ok(portfolio) => {
                    let info = format!(
                        "📦 *Text Backup loaded:*\n\
                         {} purchases  \\|  {} wallets\n\
                         {} alerts  \\|  {} transfers\n\n\
                         ✅ Portfolio restored\\.",
                        portfolio.purchases.len(),
                        portfolio.wallets.len(),
                        portfolio.alerts.len(),
                        portfolio.transfers.len(),
                    );
                    store.restore(user_id, portfolio);
                    bot.send_message(msg.chat.id, info)
                        .parse_mode(ParseMode::MarkdownV2)
                        .await?;
                    handlers::backup::auto_backup_plain(&bot, &store, user_id).await;
                    return Ok(());
                }
                Err(e) => {
                    if target_text.starts_with("backup")
                        || target_text.contains("```")
                        || is_restore_cmd
                    {
                        bot.send_message(msg.chat.id, format!("❌ Invalid text backup: {e}"))
                            .await?;
                        return Ok(());
                    }
                }
            }
        }
    }

    let user_id = msg.from().map(|u| u.id.0).unwrap_or(msg.chat.id.0 as u64);
    match parse(text) {
        Some(NlpCommand::AddPurchase {
            symbol,
            amount,
            cost_usd,
            wallet,
        }) => {
            let args = format!(
                "{symbol} {amount} {cost_usd} {}",
                wallet.unwrap_or_default()
            );
            handlers::handle_add(bot, msg, store, cmc, config, args).await?;
        }
        Some(NlpCommand::Price(syms)) => {
            let args = syms.join(" ");
            handlers::handle_price(bot, msg, user_id, store, cmc, config, args).await?;
        }
        Some(NlpCommand::Move {
            symbol,
            amount,
            from,
            to,
            fee,
        }) => {
            let fee_part = fee.map(|f| format!(" fee:{f}")).unwrap_or_default();
            let args = format!("{symbol} {amount} from:{from} to:{to}{fee_part}");
            handlers::handle_move(bot, msg, store, config, args).await?;
        }
        Some(NlpCommand::AlertAdd(args)) => {
            handlers::handle_alert_add_cmd(bot, msg, store, config, cmc, args).await?;
        }
        Some(NlpCommand::Convert { amount, from, to }) => {
            handlers::handle_convert(bot, msg, cmc, config, format!("{amount} {from} {to}"))
                .await?;
        }
        Some(NlpCommand::Backup) => {
            handlers::handle_backup(bot, msg, store, acl).await?;
        }
        Some(NlpCommand::Portfolio) => {
            handlers::handle_portfolio(bot, msg, store, cmc, config).await?;
        }
        Some(NlpCommand::Top(n)) => {
            handlers::handle_top(bot, msg, user_id, cmc, config, n.to_string()).await?;
        }
        Some(NlpCommand::Help) => {
            bot.send_message(msg.chat.id, Command::descriptions().to_string())
                .await?;
        }
        None => {
            if text.trim().starts_with('/') {
                let cmd = text.trim().split_whitespace().next().unwrap_or("/?");
                let hint = match suggest_command(cmd.trim_start_matches('/')) {
                    Some(s) => format!(" Did you mean /{s}?"),
                    None => String::new(),
                };
                bot.send_message(
                    msg.chat.id,
                    format!(
                        "❓ Unknown command {cmd}.{hint}\n\nCheck /help for the list, or just ask in plain \
                         text (e.g. \"what about ETH?\") — no command needed. If you're stuck in a \
                         dialog, press /cancel."
                    ),
                )
                .await?;
            } else {
                // Any plain text is a question — with or without a reply. When
                // the user replies to a message (the bot's forecast/alert card
                // or their own earlier message), that message becomes the
                // dialogue context, so "и чё дальше?" continues the thread
                // instead of being silently dropped.
                if !text.trim().is_empty() {
                    return handlers::handle_ask_cmd(
                        bot,
                        msg.clone(),
                        store,
                        cmc,
                        config,
                        sqlite,
                        text.to_string(),
                    )
                    .await;
                }
            }
        }
    }
    Ok(())
}

/// Canonical command words (without the leading slash) used to offer a
/// "did you mean /X?" hint when the user mistypes a command (`/tack`, `/di[`).
const KNOWN_COMMAND_WORDS: &[&str] = &[
    "start",
    "b",
    "help",
    "price",
    "long",
    "top",
    "portfolio",
    "pnl",
    "distribution",
    "add",
    "move",
    "history",
    "wallet",
    "alert",
    "convert",
    "watchlist",
    "correct",
    "adjust",
    "invested",
    "backup",
    "restore",
    "advice",
    "ai",
    "patch",
    "ask",
    "forecast",
    "dip",
    "sniper",
    "bottom",
    "analyze",
    "decide",
    "memo",
    "goal",
    "plan",
    "news",
    "trade",
    "tradetask",
    "task",
    "stats",
    "fng",
    "settings",
    "model",
    "aihealth",
    "allow",
    "revoke",
    "reset",
    "acl",
    "cancel",
    "ver",
];

/// Suggest the closest known command for a mistyped one. Returns `None` when it
/// is too far from anything (so random words don't get a bogus hint).
fn suggest_command(input: &str) -> Option<&'static str> {
    // Only ASCII words can plausibly be a mistyped command. A stray non-ASCII
    // character (`/и`, a Cyrillic look-alike) or a lone letter must not produce
    // a nonsense hint like "Did you mean /b?".
    if input.len() < 2 || !input.is_ascii() {
        return None;
    }
    let input = input.to_ascii_lowercase();
    let mut best: Option<(&'static str, usize)> = None;
    for word in KNOWN_COMMAND_WORDS {
        // A prefix match (`/port` -> /portfolio) is a strong signal on its own,
        // but only for words long enough that it isn't accidental (`/b`).
        let dist = if word.len() >= 3
            && input.len() >= 3
            && (word.starts_with(&input) || input.starts_with(word))
        {
            0
        } else {
            levenshtein(&input, word)
        };
        let max = if input.len() <= 3 { 1 } else { 2 };
        if dist <= max && best.map(|(_, d)| dist < d).unwrap_or(true) {
            best = Some((word, dist));
        }
    }
    best.map(|(w, _)| w)
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for i in 1..=a.len() {
        cur[0] = i;
        for j in 1..=b.len() {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

#[cfg(test)]
mod handler_smoke_tests {
    use super::*;

    #[test]
    fn typo_commands_get_a_suggestion() {
        assert_eq!(suggest_command("tack"), Some("task"));
        assert_eq!(suggest_command("di["), Some("dip"));
        assert_eq!(suggest_command("port"), Some("portfolio"));
        assert_eq!(suggest_command("forecas"), Some("forecast"));
        // Random words must not get a bogus hint.
        assert_eq!(suggest_command("banana"), None);
        assert_eq!(suggest_command(""), None);
        // Non-ASCII look-alikes and single letters never yield a hint.
        assert_eq!(suggest_command("и"), None);
        assert_eq!(suggest_command("v"), None);
        // A real near-miss still works.
        assert_eq!(suggest_command("alerts"), Some("alert"));
    }

    /// Regression for the 2026-11-02 outage: the branch tree started with
    /// `Update::filter_callback_query().branch(..)`, and because `a.branch(b)`
    /// only runs `b` when `a` succeeds, *every* message update was dropped as
    /// "Unhandled update" — the bot looked dead. A message must reach an
    /// endpoint (which then fails on the fake token, i.e. `Break`, not
    /// `Continue`).
    #[tokio::test]
    async fn message_update_is_dispatched() {
        std::env::set_var("TELOXIDE_TOKEN", "123456:AAHfake");
        std::env::set_var("CMC_API_KEY", "dummy");
        std::env::set_var("ALLOWED_ADMIN_IDS", "123456789");

        let config = Arc::new(crate::config::Config::from_env().unwrap());
        let sqlite = Arc::new(crate::db::SqliteStore::new(":memory:").unwrap());
        let cmc = Arc::new(crate::crypto::CryptoClient::new(
            "k",
            "",
            "",
            "",
            Some(sqlite.clone()),
        ));
        let blockchain = Arc::new(crate::crypto::BlockchainClient::new("", ""));
        let acl = Arc::new(crate::access::AccessControl::new(vec![123456789]));
        let store = Arc::new(crate::db::Store::new());
        let storage = InMemStorage::<State>::new();
        let patch_store = handlers::new_patch_store();
        let bot = Bot::new("123456:AAHfake");
        let me: teloxide::types::Me = serde_json::from_str(
            r#"{"id":123456,"is_bot":true,"first_name":"Cryptograph","username":"CryptographAppBot","can_join_groups":true,"can_read_all_group_messages":false,"supports_inline_queries":false,"can_connect_to_business":false,"has_main_web_app":false}"#,
        )
        .unwrap();

        let handler = build_handler();

        for text in [
            "/ver",
            "/b",
            "/sniper",
            "/bottom",
            "/forecast BTC",
            "просто текст",
        ] {
            let mut deps = dptree::deps![
                bot.clone(),
                me.clone(),
                store.clone(),
                cmc.clone(),
                blockchain.clone(),
                acl.clone(),
                config.clone(),
                storage.clone(),
                patch_store.clone(),
                sqlite.clone()
            ];
            let raw = format!(
                r#"{{"update_id":1,"message":{{"message_id":1,"date":0,"chat":{{"id":123456789,"type":"private","first_name":"a"}},"text":"{text}","from":{{"id":123456789,"is_bot":false,"first_name":"a"}}}}}}"#
            );
            let upd: Update = serde_json::from_str(&raw).unwrap();
            deps.insert(upd);
            let res = handler.dispatch(deps).await;
            assert!(
                !matches!(res, dptree::prelude::ControlFlow::Continue(_)),
                "{text:?} was dropped by the handler tree"
            );
        }
    }

    /// Every inbound update must land in the journal before dispatch, even
    /// when the handler does nothing visible. This guards the choke point that
    /// answers "what did the user actually send?" after the fact.
    #[tokio::test]
    async fn inbound_update_is_journaled_before_dispatch() {
        std::env::set_var("TELOXIDE_TOKEN", "123456:AAHfake");
        std::env::set_var("CMC_API_KEY", "dummy");
        std::env::set_var("ALLOWED_ADMIN_IDS", "123456789");

        let path = std::env::temp_dir().join(format!(
            "cryptograph_inbound_journal_{}_{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db_path = path.to_string_lossy().to_string();
        crate::db::SqliteStore::initialize_schema(&db_path).unwrap();

        let config = Arc::new(crate::config::Config::from_env().unwrap());
        let sqlite = Arc::new(crate::db::SqliteStore::new(&db_path).unwrap());
        let cmc = Arc::new(crate::crypto::CryptoClient::new(
            "k",
            "",
            "",
            "",
            Some(sqlite.clone()),
        ));
        let blockchain = Arc::new(crate::crypto::BlockchainClient::new("", ""));
        let acl = Arc::new(crate::access::AccessControl::new(vec![123456789]));
        let store = Arc::new(crate::db::Store::new());
        let storage = InMemStorage::<State>::new();
        let patch_store = handlers::new_patch_store();
        let bot = Bot::new("123456:AAHfake");
        let me: teloxide::types::Me = serde_json::from_str(
            r#"{"id":123456,"is_bot":true,"first_name":"Cryptograph","username":"CryptographAppBot","can_join_groups":true,"can_read_all_group_messages":false,"supports_inline_queries":false,"can_connect_to_business":false,"has_main_web_app":false}"#,
        )
        .unwrap();
        let handler = build_handler();

        let mut deps = dptree::deps![
            bot.clone(),
            me,
            acl.clone(),
            store.clone(),
            cmc.clone(),
            blockchain.clone(),
            config.clone(),
            storage.clone(),
            patch_store.clone(),
            sqlite.clone()
        ];
        let raw = r#"{"update_id":7,"message":{"message_id":1,"date":0,"chat":{"id":123456789,"type":"private","first_name":"a"},"text":"/decide BTC","from":{"id":123456789,"is_bot":false,"first_name":"a"}}}"#;
        let upd: Update = serde_json::from_str(raw).unwrap();
        deps.insert(upd);
        let _ = handler.dispatch(deps).await;

        // The journal write is fire-and-forget through the store's worker, so
        // poll briefly instead of assuming it landed synchronously.
        let mut rows = Vec::new();
        for _ in 0..40 {
            rows = sqlite.recent_journal(10).unwrap_or_default();
            if !rows.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(!rows.is_empty(), "no inbound journal row was written");
        // `/decide` also writes its own decision/answer rows; the inbound one is
        // written first, so search rather than assume ordering.
        let row = rows
            .iter()
            .find(|r| r.kind == "inbound")
            .expect("no inbound row among the journal entries");
        assert_eq!(row.command, "/decide");
        assert_eq!(row.args, "BTC");
        assert_eq!(row.user_id, 123456789);

        drop(sqlite);
        let _ = std::fs::remove_file(&path);
    }

    /// The `/aihealth` "Recheck now" button must reach a real endpoint. Buttons
    /// on rich messages used to be dropped before their handler ran, so a
    /// callback that silently does nothing is a bug class worth a test.
    #[tokio::test]
    async fn aihealth_probe_callback_is_dispatched() {
        std::env::set_var("TELOXIDE_TOKEN", "123456:AAHfake");
        std::env::set_var("CMC_API_KEY", "dummy");
        std::env::set_var("ALLOWED_ADMIN_IDS", "123456789");

        let config = Arc::new(crate::config::Config::from_env().unwrap());
        let sqlite = Arc::new(crate::db::SqliteStore::new(":memory:").unwrap());
        let cmc = Arc::new(crate::crypto::CryptoClient::new(
            "k",
            "",
            "",
            "",
            Some(sqlite.clone()),
        ));
        let blockchain = Arc::new(crate::crypto::BlockchainClient::new("", ""));
        let acl = Arc::new(crate::access::AccessControl::new(vec![123456789]));
        let store = Arc::new(crate::db::Store::new());
        let storage = InMemStorage::<State>::new();
        let patch_store = handlers::new_patch_store();
        let bot = Bot::new("123456:AAHfake");
        let me: teloxide::types::Me = serde_json::from_str(
            r#"{"id":123456,"is_bot":true,"first_name":"Cryptograph","username":"CryptographAppBot","can_join_groups":true,"can_read_all_group_messages":false,"supports_inline_queries":false,"can_connect_to_business":false,"has_main_web_app":false}"#,
        )
        .unwrap();
        let handler = build_handler();

        let mut deps = dptree::deps![
            bot.clone(),
            me.clone(),
            store.clone(),
            cmc.clone(),
            blockchain.clone(),
            acl.clone(),
            config.clone(),
            storage.clone(),
            patch_store.clone(),
            sqlite.clone()
        ];
        let upd: Update = serde_json::from_str(
            r#"{"update_id":2,"callback_query":{"id":"1","from":{"id":123456789,"is_bot":false,"first_name":"a"},"chat_instance":"x","data":"aih:probe"}}"#,
        )
        .unwrap();
        deps.insert(upd);
        let res = handler.dispatch(deps).await;
        assert!(
            !matches!(res, dptree::prelude::ControlFlow::Continue(_)),
            "aih:probe callback was dropped by the handler tree"
        );
    }

    /// A wizard state must not lock the user out of commands. Before the fix,
    /// `/cancel` and `/reset` lived behind `case![State::Idle]`, so a stuck
    /// dialog made the bot permanently mute.
    #[tokio::test]
    async fn commands_work_outside_idle() {
        use teloxide::dispatching::dialogue::Storage;

        std::env::set_var("TELOXIDE_TOKEN", "123456:AAHfake");
        std::env::set_var("CMC_API_KEY", "dummy");
        std::env::set_var("ALLOWED_ADMIN_IDS", "123456789");

        let config = Arc::new(crate::config::Config::from_env().unwrap());
        let sqlite = Arc::new(crate::db::SqliteStore::new(":memory:").unwrap());
        let cmc = Arc::new(crate::crypto::CryptoClient::new(
            "k",
            "",
            "",
            "",
            Some(sqlite.clone()),
        ));
        let blockchain = Arc::new(crate::crypto::BlockchainClient::new("", ""));
        let acl = Arc::new(crate::access::AccessControl::new(vec![123456789]));
        let store = Arc::new(crate::db::Store::new());
        let storage = InMemStorage::<State>::new();
        let patch_store = handlers::new_patch_store();
        let bot = Bot::new("123456:AAHfake");
        let me: teloxide::types::Me = serde_json::from_str(
            r#"{"id":123456,"is_bot":true,"first_name":"Cryptograph","username":"CryptographAppBot","can_join_groups":true,"can_read_all_group_messages":false,"supports_inline_queries":false,"can_connect_to_business":false,"has_main_web_app":false}"#,
        )
        .unwrap();
        let handler = build_handler();

        // Every state: a command must be dispatched, not swallowed.
        let states = [
            State::AlertStep2 {
                symbol: "BTC".into(),
                condition: AlertCondition::PriceBelow,
            },
            State::WalletStep1,
            State::TransferStep1 {
                symbol: "BTC".into(),
            },
            State::AiWizard,
        ];
        for state in states {
            storage
                .clone()
                .update_dialogue(teloxide::types::ChatId(123456789), state.clone())
                .await
                .unwrap();
            let mut deps = dptree::deps![
                bot.clone(),
                me.clone(),
                store.clone(),
                cmc.clone(),
                blockchain.clone(),
                acl.clone(),
                config.clone(),
                storage.clone(),
                patch_store.clone(),
                sqlite.clone()
            ];
            let upd: Update = serde_json::from_str(
                r#"{"update_id":1,"message":{"message_id":1,"date":0,"chat":{"id":123456789,"type":"private","first_name":"a"},"text":"/cancel","from":{"id":123456789,"is_bot":false,"first_name":"a"}}}"#,
            )
            .unwrap();
            deps.insert(upd);
            let res = handler.dispatch(deps).await;
            assert!(
                !matches!(res, dptree::prelude::ControlFlow::Continue(_)),
                "/cancel was dropped in state {:?}",
                state_name(&state)
            );
        }
    }
}

#[cfg(test)]
mod build_identity_tests {
    use super::*;

    /// Guards the `/ver` regression: the reported hash used to be the literal
    /// `dev` because only the Windows packaging script refreshed version.txt.
    #[test]
    fn build_hash_is_real() {
        let hash = build_hash();
        assert_ne!(
            hash, "dev",
            "build.rs must stamp a real hash, not the placeholder"
        );
        assert_ne!(hash, "unknown", "build.rs must always produce a hash");
        assert!(!hash.is_empty());
        assert!(
            build_timestamp().is_some(),
            "build time must be stamped too"
        );
    }

    #[test]
    fn build_summary_contains_hash() {
        let summary = build_summary();
        assert!(summary.contains(build_hash()), "{summary}");
        assert!(summary.contains(env!("CARGO_PKG_VERSION")), "{summary}");
    }
}
