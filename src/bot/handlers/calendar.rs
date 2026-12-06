//! `/calendar` — upcoming key macro / crypto dates (FOMC, CPI, NFP, options
//! expiry) rendered in Minsk time. Data is fetched live from a free public
//! economic calendar and cached for 6h so repeated calls are cheap.

use crate::crypto::calendar;
use teloxide::prelude::*;

pub async fn handle_calendar_cmd(bot: Bot, msg: Message, args: String) -> anyhow::Result<()> {
    let days = args
        .trim()
        .parse::<i64>()
        .ok()
        .filter(|d| (1..=60).contains(d))
        .unwrap_or(14);

    let text = calendar::format_telegram(days).await;
    bot.send_message(msg.chat.id, text)
        .parse_mode(teloxide::types::ParseMode::Html)
        .await?;
    Ok(())
}
