//! `/thread` — manage named `/ask` dialogue threads.
//!
//! A thread is a bounded "frame" of connected dialogue: `/ask` keeps answering
//! in the active thread until the user switches, so context stays coherent
//! without dragging the whole history into every request.

use crate::db::SqliteStore;
use std::sync::Arc;
use teloxide::prelude::*;

fn usage() -> String {
    "🧵 <b>Треды диалога</b>\n\n\
     /thread — список тредов\n\
     /thread new [имя] — создать и переключиться\n\
     /thread use N — переключиться на тред N\n\
     /thread rename N имя — переименовать\n\
     /thread del N — удалить\n\n\
     Активный тред запоминается: обычный /ask продолжает диалог в нём."
        .to_string()
}

fn render_list(threads: &[crate::db::threads::ThreadInfo]) -> String {
    if threads.is_empty() {
        return "🧵 Тредов пока нет. Создайте первый: /thread new".to_string();
    }
    let mut out = String::from("🧵 <b>Треды</b> (● — активный)\n\n");
    for t in threads {
        let mark = if t.active { "●" } else { "○" };
        let exchanges = t.messages / 2;
        out.push_str(&format!(
            "{mark} <b>#{id}</b> {name} · {exchanges} обм.\n",
            id = t.id,
            name = html_escape(&t.name),
            exchanges = exchanges,
        ));
    }
    out.push_str("\nПереключиться: /thread use N · новый: /thread new");
    out
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub async fn handle_thread_cmd(
    bot: Bot,
    msg: Message,
    sqlite: Arc<SqliteStore>,
    user_id: u64,
    args: String,
) -> anyhow::Result<()> {
    let args = args.trim();
    let mut parts = args.splitn(2, char::is_whitespace);
    let sub = parts.next().unwrap_or("").to_ascii_lowercase();
    let rest = parts.next().unwrap_or("").trim().to_string();

    let reply = match sub.as_str() {
        "" | "list" | "ls" => {
            let threads = sqlite.thread_list(user_id).await.unwrap_or_default();
            render_list(&threads)
        }
        "new" => match sqlite.thread_create(user_id, &rest).await {
            Ok(id) => format!("✅ Создан тред <b>#{id}</b> и сделан активным."),
            Err(e) => format!("❌ Не удалось создать тред: {e}"),
        },
        "use" | "switch" => match rest.trim().parse::<i64>() {
            Ok(id) => match sqlite.thread_switch(user_id, id).await {
                Ok(true) => match sqlite.thread_active_name(user_id).await {
                    Ok(name) => format!("✅ Активный тред: <b>#{id}</b> {}", html_escape(&name)),
                    Err(_) => format!("✅ Активный тред: <b>#{id}</b>"),
                },
                Ok(false) => format!("❌ Тред #{id} не найден."),
                Err(e) => format!("❌ Ошибка: {e}"),
            },
            Err(_) => "Использование: /thread use N".to_string(),
        },
        "rename" => {
            let mut it = rest.splitn(2, char::is_whitespace);
            let id = it.next().and_then(|s| s.parse::<i64>().ok());
            let new_name = it.next().unwrap_or("").trim();
            match id {
                Some(id) if !new_name.is_empty() => {
                    match sqlite.thread_rename(user_id, id, new_name).await {
                        Ok(true) => format!("✅ Тред #{id} переименован."),
                        Ok(false) => format!("❌ Тред #{id} не найден."),
                        Err(e) => format!("❌ Ошибка: {e}"),
                    }
                }
                _ => "Использование: /thread rename N имя".to_string(),
            }
        }
        "del" | "delete" | "rm" => match rest.trim().parse::<i64>() {
            Ok(id) => match sqlite.thread_delete(user_id, id).await {
                Ok(true) => format!("🗑 Тред #{id} удалён."),
                Ok(false) => format!("❌ Тред #{id} не найден."),
                Err(e) => format!("❌ Ошибка: {e}"),
            },
            Err(_) => "Использование: /thread del N".to_string(),
        },
        // Bare number: `/thread 3` switches directly.
        other => match other.parse::<i64>() {
            Ok(id) => match sqlite.thread_switch(user_id, id).await {
                Ok(true) => format!("✅ Активный тред: <b>#{id}</b>"),
                Ok(false) => format!("❌ Тред #{id} не найден."),
                Err(e) => format!("❌ Ошибка: {e}"),
            },
            Err(_) => usage(),
        },
    };

    bot.send_message(msg.chat.id, reply)
        .parse_mode(teloxide::types::ParseMode::Html)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_html() {
        assert_eq!(html_escape("a<b>&c"), "a&lt;b&gt;&amp;c");
    }
}
