//! Persistent, named `/ask` dialogue threads ("frames").
//!
//! Each user can keep several threads of connected dialogue. A thread has a
//! name and an ordered list of user/assistant messages. The active thread is
//! remembered per user, so a plain `/ask` keeps answering in the same frame
//! until the user switches.
//!
//! Memory is bounded in two places:
//! * on disk — each thread keeps at most [`THREAD_KEEP_EXCHANGES`] exchanges
//!   (ring-buffered on append), so a long-running thread cannot grow forever;
//! * in the prompt — only the last [`THREAD_PROMPT_EXCHANGES`] exchanges are
//!   injected, each truncated by the caller. This is the "economical memory
//!   zone": a thread stays coherent without dragging its whole history into
//!   every request.
//!
//! Tables are created by `init_db` (see `sqlite.rs`), and [`ensure_schema`]
//! recreates them idempotently so an older DB that never saw this module
//! self-heals on first use.

use rusqlite::{params, Connection};

use super::sqlite::SqliteStore;

/// Exchanges injected into the model prompt per `/ask` call.
pub const THREAD_PROMPT_EXCHANGES: usize = 8;
/// Exchanges kept on disk per thread (ring buffer).
pub const THREAD_KEEP_EXCHANGES: i64 = 60;
/// Name of the implicit thread created on first use.
pub const DEFAULT_THREAD_NAME: &str = "Основной";

/// One thread as shown by `/thread list`.
#[derive(Debug, Clone)]
pub struct ThreadInfo {
    pub id: i64,
    pub name: String,
    pub messages: i64,
    pub updated_at: String,
    pub active: bool,
}

/// Open a connection with a short busy timeout and an ensured schema. WAL is
/// enabled by `init_db`, so concurrent writers from different connections wait
/// instead of failing with `SQLITE_BUSY`.
fn open(db_path: &str) -> rusqlite::Result<Connection> {
    let conn = Connection::open(db_path)?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    ensure_schema(&conn)?;
    Ok(conn)
}

fn ensure_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS ask_threads (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            user_id INTEGER NOT NULL,
            name TEXT NOT NULL,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );
        CREATE INDEX IF NOT EXISTS idx_ask_threads_user
            ON ask_threads(user_id, updated_at DESC);

        CREATE TABLE IF NOT EXISTS ask_thread_messages (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            thread_id INTEGER NOT NULL,
            role TEXT NOT NULL,
            content TEXT NOT NULL,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );
        CREATE INDEX IF NOT EXISTS idx_ask_thread_msgs
            ON ask_thread_messages(thread_id, id);

        CREATE TABLE IF NOT EXISTS ask_active_thread (
            user_id INTEGER PRIMARY KEY,
            thread_id INTEGER NOT NULL,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );
        ",
    )
}

/// The active thread id, if it still exists and belongs to the user.
fn active_thread(conn: &Connection, user_id: u64) -> rusqlite::Result<Option<i64>> {
    let candidate: Option<i64> = conn
        .query_row(
            "SELECT thread_id FROM ask_active_thread WHERE user_id = ?1",
            params![user_id],
            |r| r.get(0),
        )
        .ok();
    let Some(thread_id) = candidate else {
        return Ok(None);
    };
    let exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM ask_threads WHERE id = ?1 AND user_id = ?2)",
            params![thread_id, user_id],
            |r| r.get(0),
        )
        .unwrap_or(false);
    Ok(exists.then_some(thread_id))
}

fn set_active(conn: &Connection, user_id: u64, thread_id: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO ask_active_thread (user_id, thread_id) VALUES (?1, ?2)
         ON CONFLICT(user_id) DO UPDATE SET thread_id = excluded.thread_id, updated_at = CURRENT_TIMESTAMP",
        params![user_id, thread_id],
    )?;
    Ok(())
}

fn newest_thread(conn: &Connection, user_id: u64) -> rusqlite::Result<Option<i64>> {
    match conn.query_row(
        "SELECT id FROM ask_threads WHERE user_id = ?1 ORDER BY updated_at DESC, id DESC LIMIT 1",
        params![user_id],
        |r| r.get(0),
    ) {
        Ok(id) => Ok(Some(id)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Insert one message row.
fn insert_message(
    conn: &Connection,
    thread_id: i64,
    role: &str,
    content: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO ask_thread_messages (thread_id, role, content) VALUES (?1, ?2, ?3)",
        params![thread_id, role, content],
    )?;
    Ok(())
}

/// Ring-buffer a thread down to the newest `keep` exchanges (2 rows each).
fn trim_thread(conn: &Connection, thread_id: i64, keep_exchanges: i64) -> rusqlite::Result<()> {
    let keep_rows = keep_exchanges.max(1) * 2;
    conn.execute(
        "DELETE FROM ask_thread_messages
         WHERE thread_id = ?1
           AND id <= (SELECT id FROM ask_thread_messages
                      WHERE thread_id = ?1
                      ORDER BY id DESC LIMIT 1 OFFSET ?2)",
        params![thread_id, keep_rows],
    )?;
    Ok(())
}

/// Import the legacy single-blob `/ask` history into a freshly created default
/// thread, so upgrading does not silently lose the conversation the user
/// already had. Runs only when the user has no threads yet.
fn migrate_legacy_history(conn: &Connection, user_id: u64, thread_id: i64) -> rusqlite::Result<()> {
    let data: Option<String> = conn
        .query_row(
            "SELECT data FROM ask_history WHERE user_id = ?1",
            params![user_id],
            |r| r.get(0),
        )
        .ok();
    let Some(data) = data else {
        return Ok(());
    };
    let pairs = serde_json::from_str::<Vec<(String, String)>>(&data).unwrap_or_default();
    for (q, a) in pairs {
        insert_message(conn, thread_id, "user", &q)?;
        insert_message(conn, thread_id, "assistant", &a)?;
    }
    trim_thread(conn, thread_id, THREAD_KEEP_EXCHANGES)?;
    Ok(())
}

/// Return the active thread id, creating (and optionally migrating into) a
/// default thread when the user has none.
fn ensure_active(conn: &Connection, user_id: u64) -> rusqlite::Result<i64> {
    if let Some(id) = active_thread(conn, user_id)? {
        return Ok(id);
    }
    if let Some(id) = newest_thread(conn, user_id)? {
        set_active(conn, user_id, id)?;
        return Ok(id);
    }
    conn.execute(
        "INSERT INTO ask_threads (user_id, name) VALUES (?1, ?2)",
        params![user_id, DEFAULT_THREAD_NAME],
    )?;
    let id = conn.last_insert_rowid();
    set_active(conn, user_id, id)?;
    migrate_legacy_history(conn, user_id, id)?;
    Ok(id)
}

fn thread_name(conn: &Connection, thread_id: i64) -> rusqlite::Result<String> {
    conn.query_row(
        "SELECT name FROM ask_threads WHERE id = ?1",
        params![thread_id],
        |r| r.get(0),
    )
}

/// Last `limit` exchanges of a thread, oldest first. Pairs are formed from the
/// user→assistant row order; an unanswered trailing user message is ignored.
fn load_exchanges(
    conn: &Connection,
    thread_id: i64,
    limit: usize,
) -> rusqlite::Result<Vec<(String, String)>> {
    let rows_limit = (limit.max(1) * 2) as i64;
    let mut stmt = conn.prepare(
        "SELECT role, content FROM ask_thread_messages
         WHERE thread_id = ?1 ORDER BY id DESC LIMIT ?2",
    )?;
    let mut rows = stmt.query(params![thread_id, rows_limit])?;
    let mut msgs: Vec<(String, String)> = Vec::new();
    while let Some(row) = rows.next()? {
        let role: String = row.get(0)?;
        let content: String = row.get(1)?;
        msgs.push((role, content));
    }
    msgs.reverse();
    let mut out = Vec::new();
    let mut pending_user: Option<String> = None;
    for (role, content) in msgs {
        if role == "user" {
            pending_user = Some(content);
        } else if role == "assistant" {
            if let Some(q) = pending_user.take() {
                out.push((q, content));
            }
        }
    }
    Ok(out)
}

impl SqliteStore {
    /// Active thread id (creating the default thread on first use).
    pub async fn thread_ensure_active(&self, user_id: u64) -> anyhow::Result<i64> {
        let db_path = self.db_path().to_string();
        tokio::task::spawn_blocking(move || -> anyhow::Result<i64> {
            let conn = open(&db_path)?;
            Ok(ensure_active(&conn, user_id)?)
        })
        .await?
    }

    /// Create a new thread and make it active. Returns its id.
    pub async fn thread_create(&self, user_id: u64, name: &str) -> anyhow::Result<i64> {
        let db_path = self.db_path().to_string();
        let name = name.trim().to_string();
        tokio::task::spawn_blocking(move || -> anyhow::Result<i64> {
            let conn = open(&db_path)?;
            let name = if name.is_empty() {
                format!("Тред {}", newest_thread(&conn, user_id)?.unwrap_or(0))
            } else {
                name
            };
            conn.execute(
                "INSERT INTO ask_threads (user_id, name) VALUES (?1, ?2)",
                params![user_id, name],
            )?;
            let id = conn.last_insert_rowid();
            set_active(&conn, user_id, id)?;
            Ok(id)
        })
        .await?
    }

    /// All threads of a user, newest activity first.
    pub async fn thread_list(&self, user_id: u64) -> anyhow::Result<Vec<ThreadInfo>> {
        let db_path = self.db_path().to_string();
        tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<ThreadInfo>> {
            let conn = open(&db_path)?;
            let active = ensure_active(&conn, user_id)?;
            let mut stmt = conn.prepare(
                "SELECT t.id, t.name, t.updated_at,
                        (SELECT COUNT(*) FROM ask_thread_messages m WHERE m.thread_id = t.id)
                 FROM ask_threads t
                 WHERE t.user_id = ?1
                 ORDER BY t.updated_at DESC, t.id DESC",
            )?;
            let rows = stmt.query_map(params![user_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (id, name, updated_at, messages) = row?;
                out.push(ThreadInfo {
                    id,
                    name,
                    messages,
                    updated_at,
                    active: id == active,
                });
            }
            Ok(out)
        })
        .await?
    }

    /// Switch the active thread. Returns `false` when the id is not the user's.
    pub async fn thread_switch(&self, user_id: u64, thread_id: i64) -> anyhow::Result<bool> {
        let db_path = self.db_path().to_string();
        tokio::task::spawn_blocking(move || -> anyhow::Result<bool> {
            let conn = open(&db_path)?;
            let owned: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM ask_threads WHERE id = ?1 AND user_id = ?2)",
                    params![thread_id, user_id],
                    |r| r.get(0),
                )
                .unwrap_or(false);
            if owned {
                set_active(&conn, user_id, thread_id)?;
            }
            Ok(owned)
        })
        .await?
    }

    /// Rename a thread. Returns `false` when the id is not the user's.
    pub async fn thread_rename(
        &self,
        user_id: u64,
        thread_id: i64,
        name: &str,
    ) -> anyhow::Result<bool> {
        let db_path = self.db_path().to_string();
        let name = name.trim().to_string();
        tokio::task::spawn_blocking(move || -> anyhow::Result<bool> {
            let conn = open(&db_path)?;
            let n = conn.execute(
                "UPDATE ask_threads SET name = ?1, updated_at = CURRENT_TIMESTAMP
                 WHERE id = ?2 AND user_id = ?3",
                params![name, thread_id, user_id],
            )?;
            Ok(n > 0)
        })
        .await?
    }

    /// Delete a thread and its messages. If it was active, falls back to the
    /// newest remaining thread (or a fresh default). Returns `false` when the id
    /// is not the user's.
    pub async fn thread_delete(&self, user_id: u64, thread_id: i64) -> anyhow::Result<bool> {
        let db_path = self.db_path().to_string();
        tokio::task::spawn_blocking(move || -> anyhow::Result<bool> {
            let conn = open(&db_path)?;
            let owned: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM ask_threads WHERE id = ?1 AND user_id = ?2)",
                    params![thread_id, user_id],
                    |r| r.get(0),
                )
                .unwrap_or(false);
            if !owned {
                return Ok(false);
            }
            conn.execute(
                "DELETE FROM ask_thread_messages WHERE thread_id = ?1",
                params![thread_id],
            )?;
            conn.execute(
                "DELETE FROM ask_threads WHERE id = ?1 AND user_id = ?2",
                params![thread_id, user_id],
            )?;
            conn.execute(
                "DELETE FROM ask_active_thread WHERE user_id = ?1 AND thread_id = ?2",
                params![user_id, thread_id],
            )?;
            // Re-point the active thread if we just removed it.
            ensure_active(&conn, user_id)?;
            Ok(true)
        })
        .await?
    }

    /// Name of the active thread (creating the default on first use).
    pub async fn thread_active_name(&self, user_id: u64) -> anyhow::Result<String> {
        let db_path = self.db_path().to_string();
        tokio::task::spawn_blocking(move || -> anyhow::Result<String> {
            let conn = open(&db_path)?;
            let id = ensure_active(&conn, user_id)?;
            Ok(thread_name(&conn, id)?)
        })
        .await?
    }

    /// Active thread name plus its most recent `limit` exchanges (oldest first).
    /// This is the single read the `/ask` prompt uses.
    pub async fn load_thread_context(
        &self,
        user_id: u64,
        limit: usize,
    ) -> anyhow::Result<(String, Vec<(String, String)>)> {
        let db_path = self.db_path().to_string();
        tokio::task::spawn_blocking(move || -> anyhow::Result<(String, Vec<(String, String)>)> {
            let conn = open(&db_path)?;
            let id = ensure_active(&conn, user_id)?;
            let name = thread_name(&conn, id)?;
            let exchanges = load_exchanges(&conn, id, limit)?;
            Ok((name, exchanges))
        })
        .await?
    }

    /// Append a completed exchange to the active thread (bounded on disk).
    pub async fn append_thread_exchange(
        &self,
        user_id: u64,
        question: &str,
        answer: &str,
    ) -> anyhow::Result<()> {
        let db_path = self.db_path().to_string();
        let question = question.to_string();
        let answer = answer.to_string();
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let conn = open(&db_path)?;
            let id = ensure_active(&conn, user_id)?;
            insert_message(&conn, id, "user", &question)?;
            insert_message(&conn, id, "assistant", &answer)?;
            conn.execute(
                "UPDATE ask_threads SET updated_at = CURRENT_TIMESTAMP WHERE id = ?1",
                params![id],
            )?;
            trim_thread(&conn, id, THREAD_KEEP_EXCHANGES)?;
            Ok(())
        })
        .await?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_store() -> SqliteStore {
        static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "cryptograph_threads_test_{}_{}.db",
            std::process::id(),
            n
        ));
        let _ = std::fs::remove_file(&path);
        SqliteStore::initialize_schema(&path.to_string_lossy()).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let store = rt.block_on(async { SqliteStore::new(&path.to_string_lossy()).unwrap() });
        std::mem::forget(rt);
        store
    }

    #[test]
    fn thread_roundtrip_and_ring_buffer() {
        let store = tmp_store();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let user = 7u64;
            // First use creates a default active thread.
            let id = store.thread_ensure_active(user).await.unwrap();
            assert!(id > 0);

            // Append more exchanges than the prompt window keeps.
            for i in 0..(THREAD_PROMPT_EXCHANGES as i64 + 4) {
                let q = format!("q{i}");
                let a = format!("a{i}");
                store.append_thread_exchange(user, &q, &a).await.unwrap();
            }
            let (name, ctx) = store
                .load_thread_context(user, THREAD_PROMPT_EXCHANGES)
                .await
                .unwrap();
            assert_eq!(name, DEFAULT_THREAD_NAME);
            assert_eq!(ctx.len(), THREAD_PROMPT_EXCHANGES);
            // The newest exchange is last.
            assert_eq!(
                ctx.last().unwrap().0,
                format!("q{}", THREAD_PROMPT_EXCHANGES + 3)
            );

            // A second thread becomes active; the first is untouched.
            let id2 = store.thread_create(user, "План входа").await.unwrap();
            assert_ne!(id, id2);
            let (_n2, ctx2) = store
                .load_thread_context(user, THREAD_PROMPT_EXCHANGES)
                .await
                .unwrap();
            assert!(ctx2.is_empty(), "fresh thread must start empty");

            // Switching back restores the first thread's history.
            assert!(store.thread_switch(user, id).await.unwrap());
            let list = store.thread_list(user).await.unwrap();
            assert_eq!(list.len(), 2);
            assert!(list.iter().any(|t| t.id == id && t.active));
            assert!(list.iter().any(|t| t.id == id2 && !t.active));

            // Switching to a foreign id is rejected.
            assert!(!store.thread_switch(user, 999_999).await.unwrap());

            // Deleting the active thread falls back to a remaining one.
            assert!(store.thread_delete(user, id).await.unwrap());
            let remaining = store.thread_list(user).await.unwrap();
            assert_eq!(remaining.len(), 1);
            assert!(remaining[0].active);
        });
    }
}
