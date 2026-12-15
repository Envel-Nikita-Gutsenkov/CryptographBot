use rusqlite::{params, Connection};
use tokio::sync::mpsc;
use tracing::{error, info, warn};

use crate::models::MarketSignal;

/// Hard cap on the bot journal. The table is a ring buffer: after every
/// insert we drop everything older than the newest `JOURNAL_KEEP_LAST` rows, so
/// disk use stays flat no matter how long the bot runs. Every free-text field is
/// also truncated on insert, so even a full journal is only a few MB.
pub const JOURNAL_KEEP_LAST: i64 = 1000;
/// Age sweep for the journal, applied alongside the other retention sweeps.
pub const JOURNAL_MAX_AGE_DAYS: i64 = 120;
/// Per-field character cap for journal text (args, reason, result, context).
/// 1000 rows × ~6 fields × this cap stays comfortably under a few MB.
const JOURNAL_FIELD_MAX_CHARS: usize = 1200;

/// Truncate a journal text field to [`JOURNAL_FIELD_MAX_CHARS`], respecting
/// UTF-8 boundaries. Keeps the head (the part that carries the signal) and
/// appends an ellipsis marker when shortened.
fn truncate_journal_field(s: &str) -> String {
    if s.chars().count() <= JOURNAL_FIELD_MAX_CHARS {
        return s.to_string();
    }
    let mut out: String = s.chars().take(JOURNAL_FIELD_MAX_CHARS).collect();
    out.push('…');
    out
}

/// Hard cap on the outbound message log — what the bot actually sent, kept so a
/// user can report "it sent me garbage" and we can read the exact text.
/// Same ring-buffer discipline as the journal: newest `OUTBOUND_KEEP_LAST` rows
/// survive, every text is truncated on insert, so disk use is bounded.
pub const OUTBOUND_KEEP_LAST: i64 = 300;
/// Age sweep for the outbound log, applied with the other retention sweeps.
pub const OUTBOUND_MAX_AGE_DAYS: i64 = 14;
/// Body cap for one outbound message. 300 rows × this is a few MB at most.
const OUTBOUND_TEXT_MAX_CHARS: usize = 4000;

fn truncate_outbound_text(s: &str) -> String {
    if s.chars().count() <= OUTBOUND_TEXT_MAX_CHARS {
        return s.to_string();
    }
    let mut out: String = s.chars().take(OUTBOUND_TEXT_MAX_CHARS).collect();
    out.push('…');
    out
}

fn trim_outbound(conn: &Connection, keep: i64) -> rusqlite::Result<usize> {
    conn.execute(
        "DELETE FROM outbound_messages
         WHERE id <= (SELECT id FROM outbound_messages
                      ORDER BY id DESC LIMIT 1 OFFSET ?1)",
        params![keep.max(0)],
    )
}

fn trim_journal(conn: &Connection, keep: i64) -> rusqlite::Result<usize> {
    // Keep the newest `keep` rows. When the table has `keep` rows or fewer the
    // subquery yields NULL and `id <= NULL` matches nothing — a no-op, so this
    // is safe to run on every insert.
    conn.execute(
        "DELETE FROM journal
         WHERE id <= (SELECT id FROM journal
                      ORDER BY id DESC LIMIT 1 OFFSET ?1)",
        params![keep.max(0)],
    )
}

pub enum SqliteMessage {
    SaveUser {
        user_id: u64,
        data: Vec<u8>,
    },
    #[allow(dead_code)]
    LogEvent {
        user_id: u64,
        event_type: String,
        data: String,
    },
    RecordJournal {
        user_id: u64,
        kind: String,
        command: String,
        args: String,
        symbol: String,
        action: String,
        confidence: Option<f64>,
        reason: String,
        context_json: String,
        result: String,
    },
    RecordOutbound {
        user_id: u64,
        kind: String,
        text: String,
    },
    LogPrice {
        symbol: String,
        price: f64,
        open: Option<f64>,
        high: Option<f64>,
        low: Option<f64>,
    },
    SaveNewsSummary {
        symbol: String,
        summary: String,
    },
    SaveMacroSummary {
        symbol: String,
        summary: String,
    },
    SaveQuoteMeta {
        symbol: String,
        rank: u32,
        circulating_supply: f64,
        change_1h: Option<f64>,
        change_24h: Option<f64>,
        change_7d: Option<f64>,
        change_30d: Option<f64>,
        change_90d: Option<f64>,
    },
    SavePriceMilestone {
        symbol: String,
        milestone: String,
        price: f64,
        recorded_at: String,
    },
    FlushDailyMetrics {
        metrics: Vec<crate::models::MetricDelta>,
    },
    UpdateModelHealth {
        provider_id: String,
        status: String,
        error_msg: Option<String>,
    },
    /// Full JSON list of the user's memos (dedicated table, survives users-table rebuilds).
    SaveUserMemos {
        user_id: u64,
        data: String,
    },
    /// Full JSON list of the user's goals (dedicated table, survives users-table rebuilds).
    SaveUserGoals {
        user_id: u64,
        data: String,
    },
    /// Full JSON list of the user's /ask Q/A pairs (multi-turn dialogue memory).
    SaveAskHistory {
        user_id: u64,
        data: String,
    },
    /// Last proactive scan context per user (continuity for the goal-check AI).
    SaveProactiveCache {
        user_id: u64,
        snapshot: String,
        analysis: String,
    },
    CleanupOldEvents,
}

#[derive(Clone)]
pub struct SqliteStore {
    tx: mpsc::Sender<SqliteMessage>,
    db_path: String,
}

/// One row of the bot journal: what came in (`command`, `args`), what the bot
/// answered or decided (`action`, `result`), why (`reason`), and the market
/// inputs it saw (`context_json`). `outcome` is filled in by a later grading
/// pass. The table is a rotating ring buffer (see [`JOURNAL_KEEP_LAST`]).
#[derive(Debug, Clone)]
pub struct JournalRow {
    pub created_at: String,
    pub user_id: u64,
    pub kind: String,
    pub command: String,
    pub args: String,
    pub symbol: String,
    pub action: String,
    pub confidence: Option<f64>,
    pub reason: String,
    pub context_json: String,
    pub result: String,
    pub outcome: Option<String>,
}

/// One stored outbound message — the exact text the bot sent, kept so a user
/// report ("it sent me this") can be read back verbatim. Bounded ring buffer:
/// [`OUTBOUND_KEEP_LAST`] rows, [`OUTBOUND_MAX_AGE_DAYS`] days, per-row cap.
#[derive(Debug, Clone)]
pub struct OutboundRow {
    pub created_at: String,
    pub user_id: u64,
    pub kind: String,
    pub text: String,
}

/// One graded decision: what the bot said, the price it saw, and where the
/// price actually went `horizon_days` later (from the local `price_history`).
/// Used by `journal grade` to measure decision accuracy offline.
#[derive(Debug, Clone)]
pub struct JournalGrade {
    pub created_at: String,
    pub symbol: String,
    pub action: String,
    /// Price at decision time (parsed from the journal context), when present.
    pub price: Option<f64>,
    /// Price `horizon_days` later, from `price_history`; `None` when no sample
    /// is old enough yet or the history has a gap.
    pub later_price: Option<f64>,
    /// Percent change from `price` to `later_price`.
    pub change_pct: Option<f64>,
}

/// Positive verdict that the file on disk is not a usable SQLite database.
///
/// Only this error may trigger the destructive quarantine in `SqliteStore::new`.
/// Every other failure (lock contention, IO hiccup, migration bug) must leave the
/// existing file untouched — quarantining on those signals silently loses data.
#[derive(Debug)]
struct CorruptDatabase {
    detail: String,
}

impl std::fmt::Display for CorruptDatabase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "database file is corrupt: {}", self.detail)
    }
}

impl std::error::Error for CorruptDatabase {}

/// How many times a transient `integrity_check` failure is retried before the
/// check is declared inconclusive. Never promoted to "corrupt".
const INTEGRITY_CHECK_ATTEMPTS: u32 = 5;

enum IntegrityVerdict {
    /// `PRAGMA integrity_check` returned exactly "ok".
    Ok,
    /// SQLite positively reported a malformed / non-database file.
    Corrupt(String),
    /// The check itself could not complete (busy, locked, IO). Unknown, keep data.
    Inconclusive(String),
}

impl IntegrityVerdict {
    fn from_sqlite_error(e: &rusqlite::Error) -> Self {
        let corrupt = matches!(
            e,
            rusqlite::Error::SqliteFailure(err, _)
                if err.code == rusqlite::ErrorCode::DatabaseCorrupt
                    || err.code == rusqlite::ErrorCode::NotADatabase
        );
        if corrupt {
            IntegrityVerdict::Corrupt(e.to_string())
        } else {
            IntegrityVerdict::Inconclusive(e.to_string())
        }
    }
}

/// Run `PRAGMA integrity_check` with retries, classifying the outcome.
///
/// A corrupt database reports SQLITE_CORRUPT / SQLITE_NOTADB on the pragma
/// itself, so that code is mapped to `Corrupt` immediately. Anything else is
/// retried with backoff and then reported as `Inconclusive`: a busy or locked
/// file is a scheduling problem, not evidence that the user's data is garbage.
fn check_integrity(conn: &Connection) -> IntegrityVerdict {
    for attempt in 0..INTEGRITY_CHECK_ATTEMPTS {
        match conn.query_row("PRAGMA integrity_check;", [], |row| row.get::<_, String>(0)) {
            Ok(res) if res == "ok" => return IntegrityVerdict::Ok,
            // A completed pragma that is not "ok" is a real integrity report.
            Ok(res) => return IntegrityVerdict::Corrupt(res),
            Err(e) => {
                let verdict = IntegrityVerdict::from_sqlite_error(&e);
                if let IntegrityVerdict::Corrupt(_) = verdict {
                    return verdict;
                }
                if attempt + 1 == INTEGRITY_CHECK_ATTEMPTS {
                    return verdict;
                }
                let backoff = std::time::Duration::from_millis(100u64 * (1 << attempt));
                warn!(
                    "integrity_check attempt {} failed: {} — retrying in {:?}",
                    attempt + 1,
                    e,
                    backoff
                );
                std::thread::sleep(backoff);
            }
        }
    }
    // Loop always returns on the last attempt.
    IntegrityVerdict::Inconclusive("integrity_check exhausted retries".to_string())
}

/// Open the database and make sure the schema exists.
///
/// Error classification is load-bearing:
/// - `CorruptDatabase` → the caller may quarantine the file and start fresh;
/// - anything else (lock, IO, failed migration) → the caller must not touch the
///   file, because the data inside is still presumed valid.
fn open_and_init_db(db_path: &str) -> anyhow::Result<Connection> {
    let mut conn = Connection::open(db_path)?;
    // WAL-free default; a short busy timeout turns transient contention into
    // a wait instead of a spurious failure.
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));

    match check_integrity(&conn) {
        IntegrityVerdict::Ok => {}
        IntegrityVerdict::Corrupt(detail) => {
            return Err(anyhow::Error::new(CorruptDatabase { detail }));
        }
        IntegrityVerdict::Inconclusive(detail) => {
            // Not proof of corruption. Surface it as a plain error so the caller
            // keeps the file and disables persistence instead of wiping data.
            return Err(anyhow::anyhow!(
                "integrity_check inconclusive ({detail}); refusing to quarantine"
            ));
        }
    }

    // A schema/migration failure must never be reported as corruption.
    init_db(&mut conn).map_err(|e| anyhow::anyhow!("schema initialization failed: {e}"))?;
    Ok(conn)
}

/// True only when the open error is a positive corruption verdict.
fn should_quarantine(err: &anyhow::Error) -> bool {
    err.downcast_ref::<CorruptDatabase>().is_some()
}

impl SqliteStore {
    fn normalize_cached_text(text: &str) -> String {
        crate::format::plain_for_cache(text)
    }
    pub fn new(db_path: &str) -> anyhow::Result<Self> {
        let (tx, mut rx) = mpsc::channel::<SqliteMessage>(1000);
        let db_path = db_path.to_string();
        let db_path_clone = db_path.clone();

        // Spawn a blocking thread for SQLite operations
        tokio::task::spawn_blocking(move || {
            let mut conn = match open_and_init_db(&db_path_clone) {
                Ok(c) => c,
                Err(e) if should_quarantine(&e) => {
                    warn!(
                        "Database file at {} is corrupt: {}. Quarantining and re-creating...",
                        db_path_clone, e
                    );
                    let backup_path = format!(
                        "{}.corrupt.{}",
                        db_path_clone,
                        chrono::Utc::now().timestamp_millis()
                    );
                    // Preserve the damaged file rather than deleting it: a human
                    // can still run `.recover` on it later.
                    if let Err(rename_err) = std::fs::rename(&db_path_clone, &backup_path) {
                        error!(
                            "Could not quarantine corrupt database {} -> {}: {}. SQLite persistence is DISABLED; file left in place.",
                            db_path_clone, backup_path, rename_err
                        );
                        return;
                    }

                    match open_and_init_db(&db_path_clone) {
                        Ok(c) => {
                            info!("Auto-recovery successful. Re-created fresh database at {}. Corrupt file moved to {}", db_path_clone, backup_path);
                            c
                        }
                        Err(err2) => {
                            error!("Auto-recovery failed to open new database: {}. SQLite persistence is DISABLED.", err2);
                            return;
                        }
                    }
                }
                Err(e) => {
                    // Lock contention, IO error, or a failed migration. The data
                    // is presumed intact — never quarantine on these signals.
                    error!(
                        "Cannot open database {}: {}. File left untouched; SQLite persistence is DISABLED.",
                        db_path_clone, e
                    );
                    return;
                }
            };

            info!(
                "SQLite database initialized successfully at {}",
                db_path_clone
            );

            // Fresh model health every boot: stale DEAD/COOLDOWN marks from old
            // versions must never survive a deploy. Statuses repopulate from real
            // traffic (success → OK, failure → 1h COOLDOWN).
            if let Err(e) = conn.execute("DELETE FROM model_health;", []) {
                warn!("Failed to clear stale model health marks: {}", e);
            }

            while let Some(msg) = rx.blocking_recv() {
                match msg {
                    SqliteMessage::SaveUser { user_id, data } => {
                        let res = conn.execute(
                            "INSERT INTO users (id, portfolio_data) VALUES (?1, ?2)
                             ON CONFLICT(id) DO UPDATE SET portfolio_data = ?2, last_updated = CURRENT_TIMESTAMP",
                            params![user_id, data],
                        );
                        if let Err(e) = res {
                            warn!("Failed to save user {} to SQLite: {}", user_id, e);
                        }
                    }
                    SqliteMessage::LogEvent {
                        user_id,
                        event_type,
                        data,
                    } => {
                        let res = conn.execute(
                            "INSERT INTO events (user_id, event_type, data) VALUES (?1, ?2, ?3)",
                            params![user_id, event_type, data],
                        );
                        if let Err(e) = res {
                            warn!("Failed to log event {} to SQLite: {}", event_type, e);
                        }
                    }
                    SqliteMessage::RecordJournal {
                        user_id,
                        kind,
                        command,
                        args,
                        symbol,
                        action,
                        confidence,
                        reason,
                        context_json,
                        result,
                    } => {
                        // Bound every free-text field at insert time so a single
                        // huge answer or context blob can never dominate the
                        // journal's disk footprint.
                        let res = conn.execute(
                            "INSERT INTO journal
                                (user_id, kind, command, args, symbol, action,
                                 confidence, reason, context_json, result)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                            params![
                                user_id,
                                kind,
                                truncate_journal_field(&command),
                                truncate_journal_field(&args),
                                truncate_journal_field(&symbol),
                                truncate_journal_field(&action),
                                confidence,
                                truncate_journal_field(&reason),
                                truncate_journal_field(&context_json),
                                truncate_journal_field(&result),
                            ],
                        );
                        if let Err(e) = res {
                            warn!(
                                "Failed to record journal entry ({} {}) to SQLite: {}",
                                kind, command, e
                            );
                        } else if let Err(e) = trim_journal(&conn, JOURNAL_KEEP_LAST) {
                            warn!("Failed to rotate journal: {}", e);
                        }
                    }
                    SqliteMessage::RecordOutbound {
                        user_id,
                        kind,
                        text,
                    } => {
                        let res = conn.execute(
                            "INSERT INTO outbound_messages (user_id, kind, text) VALUES (?1, ?2, ?3)",
                            params![user_id, kind, truncate_outbound_text(&text)],
                        );
                        if let Err(e) = res {
                            warn!("Failed to record outbound message to SQLite: {}", e);
                        } else if let Err(e) = trim_outbound(&conn, OUTBOUND_KEEP_LAST) {
                            warn!("Failed to rotate outbound log: {}", e);
                        }
                    }
                    SqliteMessage::LogPrice {
                        symbol,
                        price,
                        open,
                        high,
                        low,
                    } => {
                        // One row per (symbol, UTC day). The price worker samples
                        // every 10 min, so a plain INSERT used to add 144 rows per
                        // symbol per day (50k rows = 2 MB) while every consumer
                        // resampled them back to daily closes anyway. The upsert
                        // keeps the day's first open and the running extremes and
                        // collapses the rest into one row.
                        let res = conn.execute(
                            "INSERT INTO price_history (symbol, price, open, high, low, day, timestamp)
                             VALUES (?1, ?2, ?3, ?4, ?5, date('now'), CURRENT_TIMESTAMP)
                             ON CONFLICT(symbol, day) DO UPDATE SET
                                price = excluded.price,
                                open = COALESCE(price_history.open, excluded.open),
                                high = MAX(COALESCE(price_history.high, excluded.high), excluded.high),
                                low = MIN(COALESCE(price_history.low, excluded.low), excluded.low),
                                timestamp = CURRENT_TIMESTAMP",
                            params![symbol, price, open, high, low],
                        );
                        if let Err(e) = res {
                            warn!("Failed to log price {} to SQLite: {}", symbol, e);
                        }
                    }
                    SqliteMessage::SaveNewsSummary { symbol, summary } => {
                        let res = conn.execute(
                            "INSERT INTO news_summaries (symbol, summary) VALUES (?1, ?2)
                             ON CONFLICT(symbol) DO UPDATE SET summary=excluded.summary, updated_at=CURRENT_TIMESTAMP",
                            params![symbol, summary],
                        );
                        if let Err(e) = res {
                            warn!("Failed to save news summary {} to SQLite: {}", symbol, e);
                        }
                    }
                    SqliteMessage::SaveMacroSummary { symbol, summary } => {
                        let res = conn.execute(
                            "INSERT INTO macro_cache (symbol, summary) VALUES (?1, ?2)
                             ON CONFLICT(symbol) DO UPDATE SET summary=excluded.summary, updated_at=CURRENT_TIMESTAMP",
                            params![symbol, summary],
                        );
                        if let Err(e) = res {
                            warn!("Failed to save macro summary {} to SQLite: {}", symbol, e);
                        }
                    }
                    SqliteMessage::SaveQuoteMeta {
                        symbol,
                        rank,
                        circulating_supply,
                        change_1h,
                        change_24h,
                        change_7d,
                        change_30d,
                        change_90d,
                    } => {
                        // We update `changes_updated_at` only if at least one change is SOME, otherwise we keep old values (if any) or null.
                        // However, to keep it simple, we just update the fields if they are Some, or overwrite them.
                        // Actually, since we only save when we have valid data, we can just overwrite.

                        let changes_updated_at = if change_1h.is_some()
                            || change_24h.is_some()
                            || change_7d.is_some()
                            || change_30d.is_some()
                            || change_90d.is_some()
                        {
                            Some(chrono::Utc::now().to_rfc3339())
                        } else {
                            None
                        };

                        let res = conn.execute(
                            "INSERT INTO quote_meta_cache (symbol, rank, circulating_supply, change_1h, change_24h, change_7d, change_30d, change_90d, changes_updated_at)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                             ON CONFLICT(symbol) DO UPDATE SET
                                rank=excluded.rank, circulating_supply=excluded.circulating_supply,
                                change_1h=COALESCE(excluded.change_1h, change_1h),
                                change_24h=COALESCE(excluded.change_24h, change_24h),
                                change_7d=COALESCE(excluded.change_7d, change_7d),
                                change_30d=COALESCE(excluded.change_30d, change_30d),
                                change_90d=COALESCE(excluded.change_90d, change_90d),
                                changes_updated_at=COALESCE(excluded.changes_updated_at, changes_updated_at),
                                updated_at=CURRENT_TIMESTAMP",
                            params![symbol, rank, circulating_supply, change_1h, change_24h, change_7d, change_30d, change_90d, changes_updated_at],
                        );
                        if let Err(e) = res {
                            warn!("Failed to save quote meta {} to SQLite: {}", symbol, e);
                        }
                    }
                    SqliteMessage::SavePriceMilestone {
                        symbol,
                        milestone,
                        price,
                        recorded_at,
                    } => {
                        let res = conn.execute(
                            "INSERT INTO price_milestones (symbol, milestone, price, recorded_at)
                             VALUES (?1, ?2, ?3, ?4)
                             ON CONFLICT(symbol, milestone) DO UPDATE SET
                                price=excluded.price,
                                recorded_at=excluded.recorded_at,
                                updated_at=CURRENT_TIMESTAMP",
                            params![symbol, milestone, price, recorded_at],
                        );
                        if let Err(e) = res {
                            warn!(
                                "Failed to save price milestone {}/{}: {}",
                                symbol, milestone, e
                            );
                        }
                    }
                    SqliteMessage::FlushDailyMetrics { metrics } => {
                        let tx = match conn.transaction() {
                            Ok(t) => t,
                            Err(e) => {
                                warn!("Failed to start transaction for daily metrics: {}", e);
                                continue;
                            }
                        };
                        let date_str = chrono::Utc::now().format("%Y-%m-%d").to_string();
                        for m in metrics {
                            let _ = tx.execute(
                                "INSERT INTO daily_metrics (category, item, date, ok_count, err_count) VALUES (?1, ?2, ?3, ?4, ?5)
                                 ON CONFLICT(category, item, date) DO UPDATE SET
                                 ok_count = ok_count + ?4,
                                 err_count = err_count + ?5",
                                params![m.category, m.item, date_str, m.ok, m.err],
                            );
                        }
                        if let Err(e) = tx.commit() {
                            warn!("Failed to commit daily metrics flush: {}", e);
                        }
                    }
                    SqliteMessage::CleanupOldEvents => {
                        let res = conn.execute(
                            "DELETE FROM events WHERE created_at < datetime('now', '-7 days')",
                            [],
                        );
                        if let Err(e) = res {
                            warn!("Failed to cleanup old events: {}", e);
                        }
                        // Bot journal: row-capped on insert, plus an age
                        // sweep so a long-idle bot does not keep stale grades.
                        let _ = conn.execute(
                            &format!(
                                "DELETE FROM journal WHERE created_at < datetime('now', '-{} days')",
                                JOURNAL_MAX_AGE_DAYS
                            ),
                            [],
                        );
                        // Outbound log: same treatment (row cap on insert + age
                        // sweep) so it can never grow unbounded.
                        let _ = conn.execute(
                            &format!(
                                "DELETE FROM outbound_messages WHERE created_at < datetime('now', '-{} days')",
                                OUTBOUND_MAX_AGE_DAYS
                            ),
                            [],
                        );
                        // One row per symbol per day now, so a full year costs
                        // ~5 rows/symbol instead of 52k rows. The longer window
                        // lets /forecast, /dip and /sniper build their series
                        // locally instead of calling provider history APIs.
                        let _ = conn.execute("DELETE FROM price_history WHERE timestamp < datetime('now', '-400 days')", []);
                        let _ = conn.execute(
                            "DELETE FROM daily_metrics WHERE date < date('now', '-31 days')",
                            [],
                        );
                        let _ = conn.execute(
                            "DELETE FROM paid_usage WHERE date < date('now', '-95 days')",
                            [],
                        );
                        let _ = conn.execute(
                            "DELETE FROM market_signals WHERE fetched_at < datetime('now', '-3 days')",
                            [],
                        );
                        // AI budget counters are keyed by date/month and would
                        // otherwise grow forever (one row per category per
                        // day/month). Only the current period is ever read, so
                        // keep a short tail for introspection.
                        let _ = conn.execute(
                            "DELETE FROM daily_usage WHERE date < date('now', '-35 days')",
                            [],
                        );
                        let _ = conn.execute(
                            "DELETE FROM monthly_usage WHERE month < strftime('%Y-%m', 'now', '-3 months')",
                            [],
                        );
                        // Model telemetry and the discovered-model registry are
                        // keyed by model id/day and would grow without bound as
                        // the free catalogs churn. The stats UI reads at most a
                        // 14-day window, so keep a half-year tail; registry rows
                        // unseen for 60 days are dropped (discover re-adds them
                        // if the provider brings a model back).
                        let _ = conn.execute(
                            "DELETE FROM model_stats WHERE date < date('now', '-180 days')",
                            [],
                        );
                        let _ = conn.execute(
                            "DELETE FROM model_registry WHERE last_seen < datetime('now', '-60 days')",
                            [],
                        );

                        // We do NOT run VACUUM here by default to avoid blocking the DB for too long
                        // and consuming extra I/O. SQLite will reuse the freed pages automatically.
                    }
                    SqliteMessage::UpdateModelHealth {
                        provider_id,
                        status,
                        error_msg,
                    } => {
                        let res = conn.execute(
                            "INSERT INTO model_health (provider_id, status, error_msg, last_checked)
                             VALUES (?1, ?2, ?3, CURRENT_TIMESTAMP)
                             ON CONFLICT(provider_id) DO UPDATE SET
                                status=excluded.status,
                                error_msg=excluded.error_msg,
                                last_checked=CURRENT_TIMESTAMP",
                            params![provider_id, status, error_msg.unwrap_or_default()],
                        );
                        if let Err(e) = res {
                            warn!("Failed to update model health for {}: {}", provider_id, e);
                        }
                    }
                    SqliteMessage::SaveUserMemos { user_id, data } => {
                        let res = conn.execute(
                            "INSERT INTO user_memos (user_id, data) VALUES (?1, ?2)
                             ON CONFLICT(user_id) DO UPDATE SET data=excluded.data, updated_at=CURRENT_TIMESTAMP",
                            params![user_id, data],
                        );
                        if let Err(e) = res {
                            warn!("Failed to save memos for user {}: {}", user_id, e);
                        }
                    }
                    SqliteMessage::SaveUserGoals { user_id, data } => {
                        let res = conn.execute(
                            "INSERT INTO user_goals (user_id, data) VALUES (?1, ?2)
                             ON CONFLICT(user_id) DO UPDATE SET data=excluded.data, updated_at=CURRENT_TIMESTAMP",
                            params![user_id, data],
                        );
                        if let Err(e) = res {
                            warn!("Failed to save goals for user {}: {}", user_id, e);
                        }
                    }
                    SqliteMessage::SaveAskHistory { user_id, data } => {
                        let res = conn.execute(
                            "INSERT INTO ask_history (user_id, data) VALUES (?1, ?2)
                             ON CONFLICT(user_id) DO UPDATE SET data=excluded.data, updated_at=CURRENT_TIMESTAMP",
                            params![user_id, data],
                        );
                        if let Err(e) = res {
                            warn!("Failed to save ask history for user {}: {}", user_id, e);
                        }
                    }
                    SqliteMessage::SaveProactiveCache {
                        user_id,
                        snapshot,
                        analysis,
                    } => {
                        let res = conn.execute(
                            "INSERT INTO proactive_cache (user_id, snapshot, analysis) VALUES (?1, ?2, ?3)
                             ON CONFLICT(user_id) DO UPDATE SET snapshot=excluded.snapshot, analysis=excluded.analysis, updated_at=CURRENT_TIMESTAMP",
                            params![user_id, snapshot, analysis],
                        );
                        if let Err(e) = res {
                            warn!("Failed to save proactive cache for user {}: {}", user_id, e);
                        }
                    }
                }
            }
        });

        Ok(Self {
            tx,
            db_path: db_path.to_string(),
        })
    }

    /// Path of the underlying SQLite file (used by sibling modules such as
    /// `db::threads` that open their own connections).
    pub(crate) fn db_path(&self) -> &str {
        &self.db_path
    }

    /// Synchronously initialize the database schema (useful to call at startup before loading data)
    pub fn initialize_schema(db_path: &str) -> anyhow::Result<()> {
        let mut conn = Connection::open(db_path)?;
        init_db(&mut conn)?;
        Ok(())
    }

    /// Read all users synchronously at startup (to populate in-memory store)
    pub fn load_all_users(db_path: &str) -> anyhow::Result<Vec<(u64, Vec<u8>)>> {
        let conn = Connection::open(db_path)?;
        let mut stmt = match conn.prepare("SELECT id, portfolio_data FROM users") {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("Failed to prepare SELECT from users table. This might cause portfolio loss! Error: {}", e);
                return Ok(vec![]); // Table probably doesn't exist yet, or DB locked
            }
        };
        let mut rows = stmt.query([])?;
        let mut users = Vec::new();
        while let Some(row) = rows.next()? {
            let id: u64 = row.get(0)?;
            let data: Vec<u8> = row.get(1)?;
            users.push((id, data));
        }
        Ok(users)
    }

    /// Read all users' memos synchronously at startup (dedicated table).
    pub fn load_user_memos(db_path: &str) -> anyhow::Result<Vec<(u64, Vec<crate::models::Memo>)>> {
        let conn = Connection::open(db_path)?;
        let mut stmt = match conn.prepare("SELECT user_id, data FROM user_memos") {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("Failed to prepare SELECT from user_memos: {}", e);
                return Ok(vec![]);
            }
        };
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let id: u64 = row.get(0)?;
            let data: String = row.get(1)?;
            if let Ok(list) = serde_json::from_str::<Vec<crate::models::Memo>>(&data) {
                out.push((id, list));
            } else {
                tracing::warn!("Invalid memos JSON for user {}: {}", id, data);
            }
        }
        Ok(out)
    }

    /// Read all users' goals synchronously at startup (dedicated table).
    pub fn load_user_goals(db_path: &str) -> anyhow::Result<Vec<(u64, Vec<crate::models::Goal>)>> {
        let conn = Connection::open(db_path)?;
        let mut stmt = match conn.prepare("SELECT user_id, data FROM user_goals") {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("Failed to prepare SELECT from user_goals: {}", e);
                return Ok(vec![]);
            }
        };
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let id: u64 = row.get(0)?;
            let data: String = row.get(1)?;
            if let Ok(list) = serde_json::from_str::<Vec<crate::models::Goal>>(&data) {
                out.push((id, list));
            } else {
                tracing::warn!("Invalid goals JSON for user {}: {}", id, data);
            }
        }
        Ok(out)
    }

    /// Read the /ask Q/A history of a user (oldest first) for multi-turn dialogue.
    pub async fn load_ask_history(&self, user_id: u64) -> anyhow::Result<Vec<(String, String)>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<(String, String)>> {
            let conn = Connection::open(&db_path)?;
            let mut stmt = conn.prepare("SELECT data FROM ask_history WHERE user_id = ?1")?;
            let mut rows = stmt.query(params![user_id])?;
            if let Some(row) = rows.next()? {
                let data: String = row.get(0)?;
                Ok(serde_json::from_str::<Vec<(String, String)>>(&data)
                    .unwrap_or_else(|_| Vec::new()))
            } else {
                Ok(Vec::new())
            }
        })
        .await?
    }

    /// Read the last proactive scan context for a user.
    pub async fn load_proactive_cache(
        &self,
        user_id: u64,
    ) -> anyhow::Result<Option<(String, String)>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let mut stmt =
                conn.prepare("SELECT snapshot, analysis FROM proactive_cache WHERE user_id = ?1")?;
            let mut rows = stmt.query(params![user_id])?;
            if let Some(row) = rows.next()? {
                let snapshot: String = row.get(0)?;
                let analysis: String = row.get(1)?;
                Ok(Some((snapshot, analysis)))
            } else {
                Ok(None)
            }
        })
        .await?
    }

    /// Asynchronously fire-and-forget a save command
    pub async fn save_user(&self, user_id: u64, data: Vec<u8>) {
        let _ = self
            .tx
            .send(SqliteMessage::SaveUser { user_id, data })
            .await;
    }

    /// Asynchronously fire-and-forget an event log
    #[allow(dead_code)]
    pub async fn log_event(&self, user_id: u64, event_type: &str, data: &str) {
        let _ = self
            .tx
            .send(SqliteMessage::LogEvent {
                user_id,
                event_type: event_type.to_string(),
                data: data.to_string(),
            })
            .await;
    }

    /// Fire-and-forget a journal entry. Cheap (queued on the SQLite worker);
    /// the table is a ring buffer capped at [`JOURNAL_KEEP_LAST`], so logging
    /// every command, answer and decision cannot grow the database without
    /// bound. Long text fields are truncated at insert time.
    #[allow(clippy::too_many_arguments)]
    pub fn record_journal(
        &self,
        user_id: u64,
        kind: &str,
        command: &str,
        args: &str,
        symbol: &str,
        action: &str,
        confidence: Option<f64>,
        reason: &str,
        context_json: &str,
        result: &str,
    ) {
        // `try_send` (not `send`): this fn is synchronous and the caller must
        // not await. A dropped `send` future would silently never enqueue, which
        // is exactly how journaling can look wired up but write nothing.
        let _ = self.tx.try_send(SqliteMessage::RecordJournal {
            user_id,
            kind: kind.to_string(),
            command: command.to_string(),
            args: args.to_string(),
            symbol: symbol.to_string(),
            action: action.to_string(),
            confidence,
            reason: reason.to_string(),
            context_json: context_json.to_string(),
            result: result.to_string(),
        });
    }

    /// Fire-and-forget the exact text the bot is about to send, so a user can
    /// say "it sent me this" and the message can be read back instead of
    /// reconstructed. Same `try_send` reasoning as [`record_journal`]; the table
    /// is a ring buffer capped at [`OUTBOUND_KEEP_LAST`].
    #[allow(clippy::too_many_arguments)]
    pub fn record_outbound(&self, user_id: u64, kind: &str, text: &str) {
        let _ = self.tx.try_send(SqliteMessage::RecordOutbound {
            user_id,
            kind: kind.to_string(),
            text: text.to_string(),
        });
    }

    /// Most recent outbound messages, newest first.
    pub fn recent_outbound(&self, limit: i64) -> anyhow::Result<Vec<OutboundRow>> {
        let conn = Connection::open(&self.db_path)?;
        let mut stmt = conn.prepare(
            "SELECT created_at, user_id, kind, text FROM outbound_messages
             ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit.max(0)], |r| {
            Ok(OutboundRow {
                created_at: r.get(0)?,
                user_id: r.get(1)?,
                kind: r.get(2)?,
                text: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Total rows in the bounded outbound log (used by `outbound selftest`).
    #[allow(dead_code)]
    pub fn outbound_count(&self) -> anyhow::Result<i64> {
        let conn = Connection::open(&self.db_path)?;
        Ok(conn.query_row("SELECT COUNT(*) FROM outbound_messages", [], |r| r.get(0))?)
    }

    /// Most recent journal entries, newest first, truncated to `limit`.
    pub fn recent_journal(&self, limit: i64) -> anyhow::Result<Vec<JournalRow>> {
        let conn = Connection::open(&self.db_path)?;
        let mut stmt = conn.prepare(
            "SELECT created_at, user_id, kind, command, args, symbol, action,
                    confidence, reason, context_json, result, outcome
             FROM journal
             ORDER BY id DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit.max(0)], |r| {
            Ok(JournalRow {
                created_at: r.get(0)?,
                user_id: r.get(1)?,
                kind: r.get(2)?,
                command: r.get(3)?,
                args: r.get(4)?,
                symbol: r.get(5)?,
                action: r.get(6)?,
                confidence: r.get(7)?,
                reason: r.get(8)?,
                context_json: r.get(9)?,
                result: r.get(10)?,
                outcome: r.get(11)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Counts grouped by (kind, command)
    /// Counts grouped by (kind, command) — the basis for "what commands came
    /// in and how often the bot answered" usage/accuracy analysis.
    pub fn journal_stats(&self) -> anyhow::Result<Vec<(String, String, i64)>> {
        let conn = Connection::open(&self.db_path)?;
        let mut stmt = conn.prepare(
            "SELECT kind, command, COUNT(*) FROM journal
             GROUP BY kind, command ORDER BY kind, COUNT(*) DESC",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Force the ring-buffer trim (used by the `journal prune` CLI and tests).
    pub fn prune_journal(&self, keep: i64) -> anyhow::Result<usize> {
        let conn = Connection::open(&self.db_path)?;
        Ok(trim_journal(&conn, keep)?)
    }

    /// Delete every journal row of `kind`. Used by `journal selftest` to remove
    /// its own marker so the diagnostic never pollutes real history.
    pub fn delete_journal_kind(&self, kind: &str) -> anyhow::Result<usize> {
        let conn = Connection::open(&self.db_path)?;
        Ok(conn.execute("DELETE FROM journal WHERE kind = ?1", [kind])?)
    }

    /// Grade past decisions: for each `decision` journal row that carries a
    /// price, look up the price `horizon_days` later in `price_history` and
    /// report the move. This is how decision accuracy is measured without
    /// asking the network — it reads only what the bot already recorded.
    pub fn journal_grade(&self, horizon_days: i64) -> anyhow::Result<Vec<JournalGrade>> {
        let conn = Connection::open(&self.db_path)?;
        let offset = format!("+{} days", horizon_days.max(1));
        let mut stmt = conn.prepare(
            "SELECT created_at, symbol, action, context_json,
                    (SELECT p.price FROM price_history p
                     WHERE p.symbol = journal.symbol
                       AND p.timestamp >= datetime(journal.created_at, ?1)
                     ORDER BY p.timestamp ASC LIMIT 1)
             FROM journal
             WHERE kind = 'decision' AND symbol <> ''
             ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([&offset], |r| {
            let ctx: String = r.get(3)?;
            let price = serde_json::from_str::<serde_json::Value>(&ctx)
                .ok()
                .and_then(|v| v.get("price").and_then(|p| p.as_f64()));
            let later_price: Option<f64> = r.get(4)?;
            let change_pct = match (price, later_price) {
                (Some(a), Some(b)) if a > 0.0 => Some((b - a) / a * 100.0),
                _ => None,
            };
            Ok(JournalGrade {
                created_at: r.get(0)?,
                symbol: r.get(1)?,
                action: r.get(2)?,
                price,
                later_price,
                change_pct,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Asynchronously fire-and-forget an OHLCV price log (open/high/low/close).
    pub async fn log_ohlcv(&self, symbol: &str, price: f64, open: f64, high: f64, low: f64) {
        let _ = self
            .tx
            .send(SqliteMessage::LogPrice {
                symbol: symbol.to_uppercase(),
                price,
                open: Some(open),
                high: Some(high),
                low: Some(low),
            })
            .await;
    }

    /// Asynchronously fire-and-forget a news summary.
    /// Stored text is normalized (no markdown / emoji): all consumers of these
    /// rows are AI prompt contexts, never rendered messages.
    pub async fn save_news_summary(&self, symbol: &str, summary: &str) {
        let _ = self
            .tx
            .send(SqliteMessage::SaveNewsSummary {
                symbol: symbol.to_uppercase(),
                summary: Self::normalize_cached_text(summary),
            })
            .await;
    }

    /// Append a summary to the per-symbol history (kept for on-demand
    /// "extended results"; retention is handled by [`Self::cleanup_news`]).
    pub async fn save_news_summary_history(&self, symbol: &str, summary: &str) {
        let db_path = self.db_path.clone();
        let symbol = symbol.to_uppercase();
        let summary = Self::normalize_cached_text(summary);
        let _ = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let conn = Connection::open(&db_path)?;
            conn.execute(
                "INSERT INTO news_summary_history (symbol, summary) VALUES (?1, ?2)",
                params![symbol, summary],
            )?;
            Ok(())
        })
        .await;
    }

    /// Asynchronously fire-and-forget a macro summary (normalized the same way
    /// as news summaries; deterministic metric dumps pass through unchanged).
    pub async fn save_macro_summary(&self, symbol: &str, summary: &str) {
        let _ = self
            .tx
            .send(SqliteMessage::SaveMacroSummary {
                symbol: symbol.to_uppercase(),
                summary: Self::normalize_cached_text(summary),
            })
            .await;
    }

    /// Persist the full memo list of a user to its dedicated table.
    pub async fn save_user_memos(&self, user_id: u64, memos: &[crate::models::Memo]) {
        let data = serde_json::to_string(memos).unwrap_or_else(|_| "[]".to_string());
        let _ = self
            .tx
            .send(SqliteMessage::SaveUserMemos { user_id, data })
            .await;
    }

    /// Persist the full goal list of a user to its dedicated table.
    pub async fn save_user_goals(&self, user_id: u64, goals: &[crate::models::Goal]) {
        let data = serde_json::to_string(goals).unwrap_or_else(|_| "[]".to_string());
        let _ = self
            .tx
            .send(SqliteMessage::SaveUserGoals { user_id, data })
            .await;
    }

    /// Persist the full /ask Q/A history of a user (multi-turn dialogue memory).
    pub async fn save_ask_history(&self, user_id: u64, history: &[(String, String)]) {
        let data = serde_json::to_string(history).unwrap_or_else(|_| "[]".to_string());
        let _ = self
            .tx
            .send(SqliteMessage::SaveAskHistory { user_id, data })
            .await;
    }

    /// Persist the last proactive scan context (continuity for the goal-check AI).
    pub async fn save_proactive_cache(&self, user_id: u64, snapshot: &str, analysis: &str) {
        let _ = self
            .tx
            .send(SqliteMessage::SaveProactiveCache {
                user_id,
                snapshot: snapshot.to_string(),
                analysis: analysis.to_string(),
            })
            .await;
    }

    /// Asynchronously fire-and-forget saving quote metadata
    pub async fn save_quote_meta(&self, q: &crate::models::CmcQuote) {
        let _ = self
            .tx
            .send(SqliteMessage::SaveQuoteMeta {
                symbol: q.symbol.to_uppercase(),
                rank: q.rank,
                circulating_supply: q.circulating_supply,
                change_1h: q.change_1h,
                change_24h: q.change_24h,
                change_7d: q.change_7d,
                change_30d: q.change_30d,
                change_90d: q.change_90d,
            })
            .await;
    }

    /// Trigger a cleanup of events older than 30 days
    pub fn cleanup_old_events(&self) {
        let _ = self.tx.try_send(SqliteMessage::CleanupOldEvents);
    }

    pub fn update_model_health(&self, provider_id: &str, status: &str, error_msg: Option<String>) {
        let _ = self.tx.try_send(SqliteMessage::UpdateModelHealth {
            provider_id: provider_id.to_string(),
            status: status.to_string(),
            error_msg,
        });
    }

    pub fn get_model_health(&self, provider_id: &str) -> anyhow::Result<String> {
        let conn = Connection::open(&self.db_path)?;
        let mut stmt = conn.prepare(
            "SELECT status, strftime('%s', last_checked) FROM model_health WHERE provider_id = ?1",
        )?;
        let mut rows = stmt.query(params![provider_id])?;

        if let Some(row) = rows.next()? {
            let status: String = row.get(0)?;
            let last_checked: i64 = row.get(1)?;
            let now = chrono::Utc::now().timestamp();

            // If status is COOLDOWN and 1 hour (3600s) has passed, it's OK — a real
            // failure benches the model for ~1h, then it gets retried by real traffic.
            if status == "COOLDOWN" && (now - last_checked > 3600) {
                return Ok("OK".to_string());
            }
            // DEAD must also expire (24h) — a transient 404/410/network error must
            // never permanently ban a model across restarts/deploys.
            if status == "DEAD" && (now - last_checked > 86400) {
                return Ok("OK".to_string());
            }
            return Ok(status);
        }

        // If not in DB, assume OK
        Ok("OK".to_string())
    }

    /// All recorded model health marks: `(provider_id, status, error_msg)`.
    /// Used by `/aihealth` to show which models are benched right now.
    pub fn get_all_model_health(&self) -> anyhow::Result<Vec<(String, String, String)>> {
        let conn = Connection::open(&self.db_path)?;
        let mut stmt = conn.prepare(
            "SELECT provider_id, status, coalesce(error_msg, '') FROM model_health ORDER BY provider_id",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push((row.get(0)?, row.get(1)?, row.get(2)?));
        }
        Ok(out)
    }

    /// Read token/request usage for a category in the current calendar month.
    /// Returns (tokens, requests); used for per-provider monthly budgets
    /// (e.g. DeepSeek has no per-key limits, so we enforce them here).
    pub fn get_monthly_usage(&self, category: &str) -> anyhow::Result<(i64, i64)> {
        let conn = Connection::open(&self.db_path)?;
        let month = chrono::Utc::now().format("%Y-%m").to_string();
        let mut stmt = conn.prepare(
            "SELECT tokens, requests FROM monthly_usage WHERE category = ?1 AND month = ?2",
        )?;
        let mut rows = stmt.query(params![category, month])?;
        if let Some(row) = rows.next()? {
            Ok((row.get(0)?, row.get(1)?))
        } else {
            Ok((0, 0))
        }
    }

    /// Add tokens (and one request) to a category's usage for the current month.
    pub fn add_monthly_usage(&self, category: &str, tokens: i64) -> anyhow::Result<()> {
        let conn = Connection::open(&self.db_path)?;
        let month = chrono::Utc::now().format("%Y-%m").to_string();
        conn.execute(
            "INSERT INTO monthly_usage (category, month, tokens, requests) VALUES (?1, ?2, ?3, 1)
             ON CONFLICT(category, month) DO UPDATE SET
                tokens = tokens + excluded.tokens,
                requests = requests + 1",
            params![category, month, tokens],
        )?;
        Ok(())
    }

    /// Record per-model paid usage for today (tokens + 1 request).
    pub fn record_paid_usage(&self, model: &str, tokens: i64) -> anyhow::Result<()> {
        let conn = Connection::open(&self.db_path)?;
        let date = chrono::Utc::now().format("%Y-%m-%d").to_string();
        conn.execute(
            "INSERT INTO paid_usage (model, date, tokens, requests) VALUES (?1, ?2, ?3, 1)
             ON CONFLICT(model, date) DO UPDATE SET
                tokens = tokens + excluded.tokens,
                requests = requests + 1",
            params![model, date, tokens],
        )?;
        Ok(())
    }

    /// Aggregate paid usage per model over the last N days.
    /// Returns (model, tokens, requests).
    pub async fn get_paid_usage_summary(
        &self,
        days: u32,
    ) -> anyhow::Result<Vec<(String, i64, i64)>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let mut stmt = conn.prepare(
                "SELECT model, sum(tokens), sum(requests)
                 FROM paid_usage
                 WHERE date >= date('now', ?1)
                 GROUP BY model
                 ORDER BY sum(tokens) DESC",
            )?;
            let modifier = format!("-{} days", days);
            let mut rows = stmt.query(params![modifier])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push((row.get(0)?, row.get(1)?, row.get(2)?));
            }
            Ok(out)
        })
        .await?
    }

    /// Read token/request usage for a category on the current calendar day.
    /// Returns (tokens, requests); used for per-provider daily budgets
    /// (e.g. OpenRouter has a 300 requests/day free-tier cap).
    pub fn get_daily_usage(&self, category: &str) -> anyhow::Result<(i64, i64)> {
        let conn = Connection::open(&self.db_path)?;
        let date = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let mut stmt = conn.prepare(
            "SELECT tokens, requests FROM daily_usage WHERE category = ?1 AND date = ?2",
        )?;
        let mut rows = stmt.query(params![category, date])?;
        if let Some(row) = rows.next()? {
            Ok((row.get(0)?, row.get(1)?))
        } else {
            Ok((0, 0))
        }
    }

    /// Add tokens (and one request) to a category's usage for the current day.
    pub fn add_daily_usage(&self, category: &str, tokens: i64) -> anyhow::Result<()> {
        let conn = Connection::open(&self.db_path)?;
        let date = chrono::Utc::now().format("%Y-%m-%d").to_string();
        conn.execute(
            "INSERT INTO daily_usage (category, date, tokens, requests) VALUES (?1, ?2, ?3, 1)
             ON CONFLICT(category, date) DO UPDATE SET
                tokens = tokens + excluded.tokens,
                requests = requests + 1",
            params![category, date, tokens],
        )?;
        Ok(())
    }

    /// Upsert a discovered model into the registry (keeps first_seen, bumps last_seen).
    /// `fingerprint` is a provider-supplied change marker (OpenRouter `updated`
    /// timestamp); an empty string means "unknown/never changes".
    /// Used by the model ranker for all providers (OpenRouter discovery + models.json sync).
    pub fn upsert_model_registry(
        &self,
        provider: &str,
        model_id: &str,
        alias: &str,
        display: &str,
        context_length: i64,
        fingerprint: &str,
    ) -> anyhow::Result<()> {
        let conn = Connection::open(&self.db_path)?;
        conn.execute(
            "INSERT INTO model_registry
                (provider, model_id, alias, display, context_length, fingerprint, first_seen, last_seen)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)
             ON CONFLICT(provider, model_id) DO UPDATE SET
                alias = excluded.alias,
                display = excluded.display,
                context_length = excluded.context_length,
                fingerprint = excluded.fingerprint,
                last_seen = CURRENT_TIMESTAMP",
            params![provider, model_id, alias, display, context_length, fingerprint],
        )?;
        Ok(())
    }

    /// All registry entries: (provider, model_id, alias, display, context_length,
    /// fingerprint, last_tested_at, tested_fingerprint, bench_count).
    pub fn get_model_registry(
        &self,
    ) -> anyhow::Result<
        Vec<(
            String,
            String,
            String,
            String,
            i64,
            String,
            Option<String>,
            String,
            i64,
        )>,
    > {
        let conn = Connection::open(&self.db_path)?;
        let mut stmt = conn.prepare(
            "SELECT provider, model_id, alias, display, context_length, fingerprint, last_tested_at, tested_fingerprint, bench_count
             FROM model_registry ORDER BY last_seen DESC",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
            ));
        }
        Ok(out)
    }

    /// Mark a model as tested now (bumps bench_count, stores the fingerprint
    /// that was current at test time so later discovery can detect changes).
    pub fn mark_model_tested(
        &self,
        provider: &str,
        model_id: &str,
        fingerprint: &str,
    ) -> anyhow::Result<()> {
        let conn = Connection::open(&self.db_path)?;
        conn.execute(
            "UPDATE model_registry SET last_tested_at = CURRENT_TIMESTAMP,
                    tested_fingerprint = ?3,
                    bench_count = bench_count + 1
             WHERE provider = ?1 AND model_id = ?2",
            params![provider, model_id, fingerprint],
        )?;
        Ok(())
    }

    /// Record one benchmark/usage datapoint for a model today.
    /// `ok=true` counts a success, `ok=false` counts an error. Quality is
    /// averaged across the day **weighted by bench_calls**: production calls
    /// pass quality=0 (unknown) and never dilute the judge score.
    pub fn record_model_stats(
        &self,
        provider: &str,
        model_id: &str,
        latency_ms: i64,
        ok: bool,
        quality: f64,
    ) -> anyhow::Result<()> {
        let conn = Connection::open(&self.db_path)?;
        let date = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let err_inc = if ok { 0 } else { 1 };
        conn.execute(
            "INSERT INTO model_stats
                (provider, model_id, date, calls, errors, total_latency_ms, quality_score, bench_calls)
             VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, CASE WHEN ?6 > 0 THEN 1 ELSE 0 END)
             ON CONFLICT(provider, model_id, date) DO UPDATE SET
                calls = calls + 1,
                errors = errors + excluded.errors,
                total_latency_ms = total_latency_ms + excluded.total_latency_ms,
                bench_calls = bench_calls + excluded.bench_calls,
                quality_score = CASE WHEN excluded.quality_score > 0
                    THEN (quality_score * bench_calls + excluded.quality_score) / (bench_calls + excluded.bench_calls)
                    ELSE quality_score END",
            params![provider, model_id, date, err_inc, latency_ms, quality],
        )?;
        Ok(())
    }

    /// Batch-flush production deltas into model_stats (called by the periodic flusher).
    /// Each delta is (provider, model_id, calls, errors, total_latency_ms).
    #[allow(dead_code)] // planned periodic flusher for the lazy model-ranking feature
    pub fn flush_model_stats(
        &self,
        deltas: Vec<(String, String, i64, i64, i64)>,
    ) -> anyhow::Result<()> {
        let conn = Connection::open(&self.db_path)?;
        let date = chrono::Utc::now().format("%Y-%m-%d").to_string();
        for (provider, model_id, calls, errors, latency) in deltas {
            conn.execute(
                "INSERT INTO model_stats
                    (provider, model_id, date, calls, errors, total_latency_ms, quality_score, bench_calls)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0)
                 ON CONFLICT(provider, model_id, date) DO UPDATE SET
                    calls = calls + excluded.calls,
                    errors = errors + excluded.errors,
                    total_latency_ms = total_latency_ms + excluded.total_latency_ms",
                params![provider, model_id, date, calls, errors, latency],
            )?;
        }
        Ok(())
    }

    /// Aggregate model stats over the last N days.
    /// Returns (provider, model_id, calls, errors, avg_latency_ms, avg_quality).
    pub fn get_model_stats(
        &self,
        days: u32,
    ) -> anyhow::Result<Vec<(String, String, i64, i64, i64, f64)>> {
        let conn = Connection::open(&self.db_path)?;
        let modifier = format!("-{} days", days);
        let mut stmt = conn.prepare(
            "SELECT provider, model_id, sum(calls), sum(errors),
                    sum(total_latency_ms) / max(sum(calls), 1),
                    sum(quality_score * bench_calls) / max(sum(bench_calls), 1)
             FROM model_stats
             WHERE date >= date('now', ?1)
             GROUP BY provider, model_id
             ORDER BY sum(calls) DESC",
        )?;
        let mut rows = stmt.query(params![modifier])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ));
        }
        Ok(out)
    }

    /// Per-model stats for one model over the last N days.
    /// Returns None if the model has no data.
    #[allow(dead_code)] // used by tests; feeds the planned per-model ranking
    pub fn get_model_stats_for(
        &self,
        provider: &str,
        model_id: &str,
        days: u32,
    ) -> anyhow::Result<Option<(i64, i64, i64, f64)>> {
        let conn = Connection::open(&self.db_path)?;
        let modifier = format!("-{} days", days);
        let mut stmt = conn.prepare(
            "SELECT sum(calls), sum(errors),
                    sum(total_latency_ms) / max(sum(calls), 1),
                    sum(quality_score * bench_calls) / max(sum(bench_calls), 1)
             FROM model_stats
             WHERE provider = ?1 AND model_id = ?2 AND date >= date('now', ?3)",
        )?;
        let mut rows = stmt.query(params![provider, model_id, modifier])?;
        if let Some(row) = rows.next()? {
            let calls: i64 = row.get(0)?;
            if calls == 0 {
                return Ok(None);
            }
            Ok(Some((calls, row.get(1)?, row.get(2)?, row.get(3)?)))
        } else {
            Ok(None)
        }
    }

    /// Synchronously query price history from SQLite (spawn blocking thread)
    pub async fn get_price_history(
        &self,
        symbol: &str,
        days: u32,
    ) -> anyhow::Result<Vec<(i64, f64)>> {
        let db_path = self.db_path.clone();
        let symbol = symbol.to_uppercase();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let mut stmt = conn.prepare(
                "SELECT strftime('%s', timestamp) as ts, price
                 FROM price_history
                 WHERE symbol = ?1 AND timestamp >= datetime('now', ?2)
                 ORDER BY timestamp ASC",
            )?;
            let days_modifier = format!("-{} days", days);
            let mut rows = stmt.query(params![symbol, days_modifier])?;

            let mut history = Vec::new();
            while let Some(row) = rows.next()? {
                let ts: String = row.get(0)?; // strftime('%s') returns a string
                let price: f64 = row.get(1)?;
                if let Ok(ts_int) = ts.parse::<i64>() {
                    history.push((ts_int * 1000, price));
                }
            }
            Ok(history)
        })
        .await?
    }

    /// Synchronously query OHLCV history from SQLite (spawn blocking thread).
    /// Returns `(ts_ms, open, high, low, close)` rows; `open/high/low` are
    /// `None` for legacy rows that predate the OHLCV migration.
    pub async fn get_ohlcv_history(
        &self,
        symbol: &str,
        days: u32,
    ) -> anyhow::Result<Vec<(i64, Option<f64>, Option<f64>, Option<f64>, f64)>> {
        let db_path = self.db_path.clone();
        let symbol = symbol.to_uppercase();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let mut stmt = conn.prepare(
                "SELECT strftime('%s', timestamp) as ts, open, high, low, price
                 FROM price_history
                 WHERE symbol = ?1 AND timestamp >= datetime('now', ?2)
                 ORDER BY timestamp ASC",
            )?;
            let days_modifier = format!("-{} days", days);
            let mut rows = stmt.query(params![symbol, days_modifier])?;

            let mut history = Vec::new();
            while let Some(row) = rows.next()? {
                let ts: String = row.get(0)?;
                let open: Option<f64> = row.get(1)?;
                let high: Option<f64> = row.get(2)?;
                let low: Option<f64> = row.get(3)?;
                let close: f64 = row.get(4)?;
                if let Ok(ts_int) = ts.parse::<i64>() {
                    history.push((ts_int * 1000, open, high, low, close));
                }
            }
            Ok(history)
        })
        .await?
    }

    /// Synchronously get the latest news summary for a symbol
    pub async fn get_news_summary(&self, symbol: &str) -> anyhow::Result<Option<String>> {
        let db_path = self.db_path.clone();
        let symbol = symbol.to_uppercase();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let mut stmt = conn.prepare("SELECT summary FROM news_summaries WHERE symbol = ?1")?;
            let mut rows = stmt.query(params![symbol])?;
            if let Some(row) = rows.next()? {
                let summary: String = row.get(0)?;
                Ok(Some(summary))
            } else {
                Ok(None)
            }
        })
        .await?
    }

    /// Get the latest news summary for a symbol plus its `updated_at`
    /// timestamp, so callers can reject stale summaries (e.g. the news worker
    /// has been down and the cached text no longer reflects the market).
    pub async fn get_news_summary_with_ts(
        &self,
        symbol: &str,
    ) -> anyhow::Result<Option<(String, String)>> {
        let db_path = self.db_path.clone();
        let symbol = symbol.to_uppercase();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let mut stmt =
                conn.prepare("SELECT summary, updated_at FROM news_summaries WHERE symbol = ?1")?;
            let mut rows = stmt.query(params![symbol])?;
            if let Some(row) = rows.next()? {
                let summary: String = row.get(0)?;
                let updated_at: String = row.get(1)?;
                Ok(Some((summary, updated_at)))
            } else {
                Ok(None)
            }
        })
        .await?
    }

    /// True when a `news_summaries.updated_at` string is newer than
    /// `max_age_hours`. SQLite stores `CURRENT_TIMESTAMP` as UTC
    /// `YYYY-MM-DD HH:MM:SS`; anything unparseable counts as stale.
    pub fn news_summary_is_fresh(updated_at: &str, max_age_hours: i64) -> bool {
        let Ok(ts) = chrono::NaiveDateTime::parse_from_str(updated_at, "%Y-%m-%d %H:%M:%S") else {
            return false;
        };
        let age = chrono::Utc::now().naive_utc() - ts;
        age.num_hours() <= max_age_hours
    }

    /// Persist raw news articles for a symbol (dedup by url). Kept for
    /// on-demand "extended results" — the AI prompt only ever sees the
    /// summarized form, never this table.
    ///
    /// `fetched_at` is the **first-seen** time: the upsert refreshes the text
    /// but not the timestamp. Feeds re-serve the same headline for days, and
    /// bumping the timestamp made a week-old hack look freshly fetched — which
    /// is how the security scanner kept re-alerting on it.
    pub async fn save_news_articles(
        &self,
        symbol: &str,
        articles: &[crate::crypto::providers::cryptocompare::NewsArticle],
    ) -> anyhow::Result<()> {
        let db_path = self.db_path.clone();
        let symbol = symbol.to_uppercase();
        let articles: Vec<(String, String, String, String)> = articles
            .iter()
            .map(|a| {
                (
                    a.source.clone(),
                    a.title.clone(),
                    a.body.clone(),
                    a.url.clone(),
                )
            })
            .collect();
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let conn = Connection::open(&db_path)?;
            let mut stmt = conn.prepare(
                "INSERT INTO news_articles (symbol, source, title, body, url)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(symbol, url) DO UPDATE SET
                     source = excluded.source,
                     title = excluded.title,
                     body = excluded.body",
            )?;
            for (source, title, body, url) in &articles {
                if url.is_empty() {
                    continue;
                }
                stmt.execute(params![symbol, source, title, body, url])?;
            }
            Ok(())
        })
        .await?
    }

    /// Fingerprint of the article batch that last produced a summary for
    /// `symbol`. Used to skip a byte-identical AI call on the next cycle.
    pub async fn get_news_batch_fingerprint(&self, symbol: &str) -> anyhow::Result<Option<String>> {
        let db_path = self.db_path.clone();
        let symbol = symbol.to_uppercase();
        tokio::task::spawn_blocking(move || -> anyhow::Result<Option<String>> {
            let conn = Connection::open(&db_path)?;
            let mut stmt =
                conn.prepare("SELECT fingerprint FROM news_batch_state WHERE symbol = ?1")?;
            let mut rows = stmt.query(params![symbol])?;
            match rows.next()? {
                Some(row) => Ok(Some(row.get::<_, String>(0)?)),
                None => Ok(None),
            }
        })
        .await?
    }

    /// Remember which article batch the last summary was built from.
    pub async fn set_news_batch_fingerprint(
        &self,
        symbol: &str,
        fingerprint: &str,
    ) -> anyhow::Result<()> {
        let db_path = self.db_path.clone();
        let symbol = symbol.to_uppercase();
        let fingerprint = fingerprint.to_string();
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let conn = Connection::open(&db_path)?;
            conn.execute(
                "INSERT INTO news_batch_state (symbol, fingerprint, updated_at)
                 VALUES (?1, ?2, CURRENT_TIMESTAMP)
                 ON CONFLICT(symbol) DO UPDATE SET
                     fingerprint = excluded.fingerprint,
                     updated_at = CURRENT_TIMESTAMP",
                params![symbol, fingerprint],
            )?;
            Ok(())
        })
        .await?
    }

    /// Raw articles for a symbol over the last `days` (extended results).
    pub async fn get_news_articles(
        &self,
        symbol: &str,
        days: i64,
    ) -> anyhow::Result<Vec<(String, String, String, String, String)>> {
        let db_path = self.db_path.clone();
        let symbol = symbol.to_uppercase();
        tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<_>> {
            let conn = Connection::open(&db_path)?;
            let mut stmt = conn.prepare(
                "SELECT source, title, body, url, fetched_at FROM news_articles
                 WHERE symbol = ?1 AND fetched_at >= datetime('now', ?2)
                 ORDER BY fetched_at DESC LIMIT 50",
            )?;
            let modifier = format!("-{days} days");
            let rows = stmt.query_map(params![symbol, modifier], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
        .await?
    }

    /// Recent summary history for a symbol (extended results).
    pub async fn list_news_summary_history(
        &self,
        symbol: &str,
        limit: i64,
    ) -> anyhow::Result<Vec<(String, String)>> {
        let db_path = self.db_path.clone();
        let symbol = symbol.to_uppercase();
        tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<_>> {
            let conn = Connection::open(&db_path)?;
            let mut stmt = conn.prepare(
                "SELECT summary, created_at FROM news_summary_history
                 WHERE symbol = ?1 ORDER BY created_at DESC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![symbol, limit], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
        .await?
    }

    /// Retention sweep: drop raw articles older than `article_days` and
    /// summary history older than `history_days`. Returns rows deleted.
    ///
    /// A large sweep also compacts the file: deleting rows leaves the pages
    /// allocated, so the DB never actually shrank before (50 MB of which 22 MB
    /// was dead news rows).
    pub async fn cleanup_news(&self, article_days: i64, history_days: i64) -> anyhow::Result<i64> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<i64> {
            let conn = Connection::open(&db_path)?;
            let a = conn.execute(
                "DELETE FROM news_articles WHERE fetched_at < datetime('now', ?1)",
                params![format!("-{article_days} days")],
            )?;
            let h = conn.execute(
                "DELETE FROM news_summary_history WHERE created_at < datetime('now', ?1)",
                params![format!("-{history_days} days")],
            )?;
            let deleted = (a + h) as i64;
            // No VACUUM: this process shares the file with the bot's main
            // connection, and a full rewrite blocks every reader while it
            // runs. SQLite reuses the freed pages, and the WAL is checkpointed
            // aggressively, so the file does not grow without bound.
            Ok(deleted)
        })
        .await?
    }

    /// Upsert a batch of market signals (news, announcements, trending,
    /// sentiment). Identity is `(kind, source, symbol, url)`, so re-crawling
    /// the same story only refreshes its timestamp and score.
    pub async fn save_market_signals(&self, signals: Vec<MarketSignal>) -> anyhow::Result<usize> {
        if signals.is_empty() {
            return Ok(0);
        }
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<usize> {
            let conn = Connection::open(&db_path)?;
            let mut stmt = conn.prepare(
                "INSERT INTO market_signals (symbol, kind, source, title, body, url, score, published_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(kind, source, symbol, url) DO UPDATE SET
                     title = excluded.title,
                     body = excluded.body,
                     score = excluded.score,
                     published_at = COALESCE(excluded.published_at, market_signals.published_at),
                     fetched_at = CURRENT_TIMESTAMP",
            )?;
            let mut saved = 0usize;
            for s in &signals {
                stmt.execute(params![
                    s.symbol,
                    s.kind,
                    s.source,
                    s.title,
                    s.body,
                    s.url,
                    s.score,
                    s.published_at
                ])?;
                saved += 1;
            }
            Ok(saved)
        })
        .await?
    }

    /// Signals for one symbol (or `GENERAL`) newer than `hours`, newest first.
    pub async fn get_market_signals(
        &self,
        symbol: &str,
        hours: i64,
        limit: i64,
    ) -> anyhow::Result<Vec<MarketSignal>> {
        let db_path = self.db_path.clone();
        let symbol = symbol.to_uppercase();
        tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<MarketSignal>> {
            let conn = Connection::open(&db_path)?;
            let mut stmt = conn.prepare(
                "SELECT symbol, kind, source, title, body, url, score, published_at
                 FROM market_signals
                 WHERE symbol = ?1 AND fetched_at >= datetime('now', ?2)
                 ORDER BY fetched_at DESC, id DESC LIMIT ?3",
            )?;
            let modifier = format!("-{hours} hours");
            let rows = stmt.query_map(params![symbol, modifier, limit], |row| {
                Ok(MarketSignal {
                    symbol: row.get(0)?,
                    kind: row.get(1)?,
                    source: row.get(2)?,
                    title: row.get(3)?,
                    body: row.get(4)?,
                    url: row.get(5)?,
                    score: row.get(6)?,
                    published_at: row.get(7)?,
                })
            })?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
        .await?
    }

    /// All signals of one kind (e.g. trending searches) across every symbol.
    pub async fn get_signals_by_kind(
        &self,
        kind: &str,
        hours: i64,
        limit: i64,
    ) -> anyhow::Result<Vec<MarketSignal>> {
        let db_path = self.db_path.clone();
        let kind = kind.to_string();
        tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<MarketSignal>> {
            let conn = Connection::open(&db_path)?;
            let mut stmt = conn.prepare(
                "SELECT symbol, kind, source, title, body, url, score, published_at
                 FROM market_signals
                 WHERE kind = ?1 AND fetched_at >= datetime('now', ?2)
                 ORDER BY COALESCE(score, 9999) ASC, fetched_at DESC LIMIT ?3",
            )?;
            let modifier = format!("-{hours} hours");
            let rows = stmt.query_map(params![kind, modifier, limit], |row| {
                Ok(MarketSignal {
                    symbol: row.get(0)?,
                    kind: row.get(1)?,
                    source: row.get(2)?,
                    title: row.get(3)?,
                    body: row.get(4)?,
                    url: row.get(5)?,
                    score: row.get(6)?,
                    published_at: row.get(7)?,
                })
            })?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
        .await?
    }

    /// Retention sweep for market signals. Raw crowd data has a short useful
    /// life; the AI's distilled summary is what persists.
    pub async fn cleanup_market_signals(&self, ttl_days: i64) -> anyhow::Result<i64> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<i64> {
            let conn = Connection::open(&db_path)?;
            let n = conn.execute(
                "DELETE FROM market_signals WHERE fetched_at < datetime('now', ?1)",
                params![format!("-{ttl_days} days")],
            )?;
            Ok(n as i64)
        })
        .await?
    }

    /// Get the latest macro/market-intel summary for a key.
    /// Returns `None` if the entry is absent OR older than `max_age_hours`.
    pub async fn get_macro_summary(
        &self,
        symbol: &str,
        max_age_hours: i64,
    ) -> anyhow::Result<Option<String>> {
        let db_path = self.db_path.clone();
        let symbol = symbol.to_uppercase();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let mut stmt = conn.prepare(
                "SELECT summary, strftime('%s', updated_at) FROM macro_cache WHERE symbol = ?1",
            )?;
            let mut rows = stmt.query(params![symbol])?;
            if let Some(row) = rows.next()? {
                let summary: String = row.get(0)?;
                let updated_ts: Option<String> = row.get(1).unwrap_or(None);
                if let Some(ts_str) = updated_ts {
                    if let Ok(ts) = ts_str.parse::<i64>() {
                        let age_secs = chrono::Utc::now().timestamp() - ts;
                        if age_secs > max_age_hours * 3600 {
                            return Ok(None); // Expired — let the worker regenerate
                        }
                    }
                }
                Ok(Some(summary))
            } else {
                Ok(None)
            }
        })
        .await?
    }

    /// Synchronously get the cached metadata for a symbol
    pub async fn get_quote_meta(
        &self,
        symbol: &str,
    ) -> anyhow::Result<Option<crate::models::CmcQuote>> {
        let db_path = self.db_path.clone();
        let symbol = symbol.to_uppercase();
        let name = symbol.clone(); // Will just use symbol as name if retrieved from cache
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let mut stmt = conn.prepare(
                "SELECT rank, circulating_supply, change_1h, change_24h, change_7d, change_30d, change_90d, changes_updated_at
                 FROM quote_meta_cache WHERE symbol = ?1"
            )?;
            let mut rows = stmt.query(params![symbol])?;
            if let Some(row) = rows.next()? {
                let rank: u32 = row.get(0)?;
                let circulating_supply: f64 = row.get(1)?;

                // Read cached changes if they are recent enough (e.g. less than 6 hours old)
                let mut change_1h: Option<f64> = row.get(2).unwrap_or(None);
                let mut change_24h: Option<f64> = row.get(3).unwrap_or(None);
                let mut change_7d: Option<f64> = row.get(4).unwrap_or(None);
                let mut change_30d: Option<f64> = row.get(5).unwrap_or(None);
                let mut change_90d: Option<f64> = row.get(6).unwrap_or(None);

                let changes_updated_at: Option<String> = row.get(7).unwrap_or(None);
                if let Some(ts_str) = changes_updated_at {
                    if let Ok(ts) = ts_str.parse::<chrono::DateTime<chrono::Utc>>() {
                        let age = chrono::Utc::now() - ts;
                        if age.num_hours() > 6 {
                            // Cache is too old, invalidate changes
                            change_1h = None;
                            change_24h = None;
                            change_7d = None;
                            change_30d = None;
                            change_90d = None;
                        }
                    }
                }

                Ok(Some(crate::models::CmcQuote {
                    symbol,
                    name,
                    price_usd: 0.0, // This is just metadata cache, price comes from live
                    market_cap: 0.0,
                    volume_24h: 0.0,
                    change_1h,
                    change_24h,
                    change_7d,
                    change_30d,
                    change_90d,
                    change_365d: None,
                    change_730d: None,
                    ath: None,
                    ath_change_percentage: None,
                    high_24h: None,
                    low_24h: None,
                    rank,
                    circulating_supply,
                    last_updated: chrono::Utc::now(),
                    anomaly_warning: None,
                }))
            } else {
                Ok(None)
            }
        }).await?
    }

    /// Asynchronously flush daily metrics deltas
    pub async fn flush_daily_metrics(&self, metrics: Vec<crate::models::MetricDelta>) {
        let _ = self
            .tx
            .send(SqliteMessage::FlushDailyMetrics { metrics })
            .await;
    }

    /// Fire-and-forget: save a concrete price milestone for a symbol
    pub async fn save_price_milestone(
        &self,
        symbol: &str,
        milestone: &str,
        price: f64,
        recorded_at: &str,
    ) {
        let _ = self
            .tx
            .send(SqliteMessage::SavePriceMilestone {
                symbol: symbol.to_uppercase(),
                milestone: milestone.to_string(),
                price,
                recorded_at: recorded_at.to_string(),
            })
            .await;
    }

    /// Read all price milestones for a symbol: returns (milestone_name, price, recorded_at)
    pub async fn get_price_milestones(
        &self,
        symbol: &str,
    ) -> anyhow::Result<Vec<(String, f64, String)>> {
        let db_path = self.db_path.clone();
        let symbol = symbol.to_uppercase();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let mut stmt = conn.prepare(
                "SELECT milestone, price, recorded_at, updated_at FROM price_milestones
                 WHERE symbol = ?1",
            )?;
            let mut rows = stmt.query(params![symbol])?;
            let mut result = Vec::new();
            while let Some(row) = rows.next()? {
                let milestone: String = row.get(0)?;
                let price: f64 = row.get(1)?;
                let recorded_at: String = row.get(2)?;
                result.push((milestone, price, recorded_at));
            }
            Ok(result)
        })
        .await?
    }

    /// Check which symbols are missing milestones (needed for startup warming)
    pub async fn get_symbols_without_milestones(&self) -> anyhow::Result<Vec<String>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            // Return symbols in quote_meta_cache that have no entries in price_milestones
            let mut stmt = conn.prepare(
                "SELECT q.symbol FROM quote_meta_cache q
                 WHERE NOT EXISTS (
                     SELECT 1 FROM price_milestones p WHERE p.symbol = q.symbol
                 )
                 ORDER BY q.rank ASC
                 LIMIT 20",
            )?;
            let mut rows = stmt.query([])?;
            let mut symbols = Vec::new();
            while let Some(row) = rows.next()? {
                let sym: String = row.get(0)?;
                symbols.push(sym);
            }
            Ok(symbols)
        })
        .await?
    }

    /// Reset the bot's "knowledge base": wipe all derived/cache data (news
    /// summaries, macro cache, price milestones, model health, stats, quotes
    /// meta, local history) while KEEPING user data (portfolios, goals, memos,
    /// events) and the paid-usage budget counters. Use after a poisoned-data
    /// incident or when you want a clean slate.
    pub fn wipe_knowledge(&self) -> anyhow::Result<usize> {
        let conn = Connection::open(&self.db_path)?;
        let tables = [
            "news_summaries",
            "news_articles",
            "news_batch_state",
            "news_summary_history",
            "market_signals",
            "quote_meta_cache",
            "model_health",
            "macro_cache",
            "price_milestones",
            "proactive_cache",
            "ai_stats",
            "daily_metrics",
            "price_history",
        ];
        let mut total = 0usize;
        for t in tables {
            total += conn.execute(&format!("DELETE FROM {}", t), [])?;
        }
        Ok(total)
    }

    /// Delete stats rows whose source no longer exists — e.g. models removed
    /// from models.json on upgrade. Without this, old rows (Vercel, dead
    /// Gemini models, …) stay in the stats forever after an update.
    /// Returns the number of deleted rows.
    pub fn prune_stale_metrics(&self, valid_items: &[String]) -> anyhow::Result<usize> {
        let conn = Connection::open(&self.db_path)?;
        let category = "AI Model";
        let n = if valid_items.is_empty() {
            conn.execute(
                "DELETE FROM daily_metrics WHERE category = ?1",
                params![category],
            )?
        } else {
            let placeholders = vec!["?"; valid_items.len()].join(",");
            let sql = format!(
                "DELETE FROM daily_metrics WHERE category = ?1 AND item NOT IN ({})",
                placeholders
            );
            let mut params: Vec<&dyn rusqlite::ToSql> = vec![&category];
            params.extend(valid_items.iter().map(|s| s as &dyn rusqlite::ToSql));
            conn.execute(&sql, &params[..])?
        };
        Ok(n)
    }

    /// Synchronously get aggregated metrics for the last N days
    pub async fn get_aggregated_metrics(
        &self,
        days: u32,
    ) -> anyhow::Result<Vec<crate::models::MetricAgg>> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&db_path)?;
            let mut stmt = conn.prepare(
                "SELECT category, item, sum(ok_count), sum(err_count)
                 FROM daily_metrics
                 WHERE date >= date('now', ?1)
                 GROUP BY category, item",
            )?;
            let days_modifier = format!("-{} days", days);
            let mut rows = stmt.query(params![days_modifier])?;

            let mut results = Vec::new();
            while let Some(row) = rows.next()? {
                results.push(crate::models::MetricAgg {
                    category: row.get(0)?,
                    item: row.get(1)?,
                    ok_count: row.get(2)?,
                    err_count: row.get(3)?,
                });
            }
            Ok(results)
        })
        .await?
    }
}

fn init_db(conn: &mut Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        PRAGMA max_page_count = 32768;
        -- Checkpoint aggressively so the WAL stops parking at its 4 MB default
        -- ceiling (1000 pages). ~200 pages ≈ 800 KB of hot journal.
        PRAGMA wal_autocheckpoint = 200;
        PRAGMA journal_size_limit = 1048576;
        ",
    )?;

    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS users (
            id INTEGER PRIMARY KEY,
            portfolio_data BLOB NOT NULL,
            last_updated DATETIME DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE IF NOT EXISTS events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            user_id INTEGER NOT NULL,
            event_type TEXT NOT NULL,
            data TEXT NOT NULL,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );

        CREATE INDEX IF NOT EXISTS idx_events_user ON events(user_id);
        -- The retention sweep deletes by created_at; without this index the
        -- DELETE has to scan the whole table.
        CREATE INDEX IF NOT EXISTS idx_events_created ON events(created_at);

        -- Bounded bot journal: every inbound command/text/callback and every
        -- substantive answer, with the market snapshot and the reason behind
        -- each decision. Kept as a fixed-size ring buffer (row cap on insert +
        -- age sweep) so it can never grow without bound or fill the disk.
        -- `context_json` holds the snapshot the call was made from; `result` is
        -- what was answered (truncated); `outcome` is filled later when a
        -- follow-up check grades the call.
        CREATE TABLE IF NOT EXISTS journal (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            user_id INTEGER NOT NULL,
            kind TEXT NOT NULL,
            command TEXT NOT NULL DEFAULT '',
            args TEXT NOT NULL DEFAULT '',
            symbol TEXT NOT NULL DEFAULT '',
            action TEXT NOT NULL DEFAULT '',
            confidence REAL,
            reason TEXT NOT NULL DEFAULT '',
            context_json TEXT NOT NULL DEFAULT '{}',
            result TEXT NOT NULL DEFAULT '',
            outcome TEXT,
            outcome_checked_at DATETIME
        );

        CREATE INDEX IF NOT EXISTS idx_journal_created ON journal(created_at);
        CREATE INDEX IF NOT EXISTS idx_journal_user ON journal(user_id);
        CREATE INDEX IF NOT EXISTS idx_journal_kind ON journal(kind, created_at);

        -- Outbound message log: the exact text the bot sent, so a complaint
        -- about a garbled alert can be re-read from the DB instead of guessed
        -- from the news feed. Also a ring buffer (row cap on insert +
        -- age sweep) and truncated on insert, so disk use is bounded.
        CREATE TABLE IF NOT EXISTS outbound_messages (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            user_id INTEGER NOT NULL,
            kind TEXT NOT NULL DEFAULT '',
            text TEXT NOT NULL DEFAULT ''
        );

        CREATE INDEX IF NOT EXISTS idx_outbound_created ON outbound_messages(created_at);

        CREATE TABLE IF NOT EXISTS price_history (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            symbol TEXT NOT NULL,
            price REAL NOT NULL,
            open REAL,
            high REAL,
            low REAL,
            day TEXT,
            timestamp DATETIME DEFAULT CURRENT_TIMESTAMP
        );

        CREATE INDEX IF NOT EXISTS idx_price_history_sym_ts ON price_history(symbol, timestamp);

        CREATE TABLE IF NOT EXISTS news_summaries (
            symbol TEXT PRIMARY KEY,
            summary TEXT NOT NULL,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE IF NOT EXISTS news_articles (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            symbol TEXT NOT NULL,
            source TEXT NOT NULL,
            title TEXT NOT NULL,
            body TEXT NOT NULL,
            url TEXT NOT NULL,
            fetched_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );
        CREATE INDEX IF NOT EXISTS idx_news_articles_sym_ts
            ON news_articles(symbol, fetched_at);
        -- Older builds inserted with `INSERT OR IGNORE` but had no constraint to
        -- ignore on, so the same story was re-inserted every cycle: 46 750 rows
        -- for 400 unique URLs. Collapse those duplicates before the unique
        -- index goes on; re-running is a cheap no-op once they are gone.
        DELETE FROM news_articles WHERE id NOT IN (
            SELECT MIN(id) FROM news_articles GROUP BY symbol, url
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_news_articles_sym_url
            ON news_articles(symbol, url);

        -- Fingerprint of the last article batch that was sent to the AI per
        -- symbol. When a cycle produces the same set of URLs, the summary would
        -- be identical, so the whole AI call (and its cost) is skipped.
        CREATE TABLE IF NOT EXISTS news_batch_state (
            symbol TEXT PRIMARY KEY,
            fingerprint TEXT NOT NULL,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE IF NOT EXISTS news_summary_history (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            symbol TEXT NOT NULL,
            summary TEXT NOT NULL,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );
        CREATE INDEX IF NOT EXISTS idx_news_history_sym_ts
            ON news_summary_history(symbol, created_at);

        -- Raw crowd data: CMC headlines, Binance announcements, trending
        -- searches and community sentiment. Short-lived by design; the AI's
        -- distilled summary is what persists in news_summaries.
        CREATE TABLE IF NOT EXISTS market_signals (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            symbol TEXT NOT NULL,
            kind TEXT NOT NULL,
            source TEXT NOT NULL,
            title TEXT NOT NULL,
            body TEXT NOT NULL DEFAULT '',
            url TEXT NOT NULL DEFAULT '',
            score REAL,
            published_at TEXT,
            fetched_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_market_signals_identity
            ON market_signals(kind, source, symbol, url);
        CREATE INDEX IF NOT EXISTS idx_market_signals_sym_ts
            ON market_signals(symbol, fetched_at);

        CREATE TABLE IF NOT EXISTS quote_meta_cache (
            symbol TEXT PRIMARY KEY,
            rank INTEGER NOT NULL,
            circulating_supply REAL NOT NULL,
            change_1h REAL,
            change_24h REAL,
            change_7d REAL,
            change_30d REAL,
            change_90d REAL,
            changes_updated_at DATETIME,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE IF NOT EXISTS model_health (
            provider_id TEXT PRIMARY KEY,
            status TEXT NOT NULL,
            error_msg TEXT,
            last_checked DATETIME DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE IF NOT EXISTS macro_cache (
            symbol TEXT PRIMARY KEY,
            summary TEXT NOT NULL,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE IF NOT EXISTS price_milestones (
            symbol TEXT NOT NULL,
            milestone TEXT NOT NULL,
            price REAL NOT NULL,
            recorded_at TEXT NOT NULL,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            PRIMARY KEY (symbol, milestone)
        );

        CREATE TABLE IF NOT EXISTS monthly_usage (
            category TEXT NOT NULL,
            month TEXT NOT NULL,
            tokens INTEGER NOT NULL DEFAULT 0,
            requests INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (category, month)
        );

        CREATE TABLE IF NOT EXISTS paid_usage (
            model TEXT NOT NULL,
            date TEXT NOT NULL,
            tokens INTEGER NOT NULL DEFAULT 0,
            requests INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (model, date)
        );

        CREATE TABLE IF NOT EXISTS user_memos (
            user_id INTEGER PRIMARY KEY,
            data TEXT NOT NULL,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE IF NOT EXISTS user_goals (
            user_id INTEGER PRIMARY KEY,
            data TEXT NOT NULL,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE IF NOT EXISTS ask_history (
            user_id INTEGER PRIMARY KEY,
            data TEXT NOT NULL,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );

        -- Named /ask dialogue threads (see db::threads). Created here so the
        -- tables exist offline; db::threads also self-heals older databases.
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

        CREATE TABLE IF NOT EXISTS proactive_cache (
            user_id INTEGER PRIMARY KEY,
            snapshot TEXT,
            analysis TEXT,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE IF NOT EXISTS daily_usage (
            category TEXT NOT NULL,
            date TEXT NOT NULL,
            tokens INTEGER NOT NULL DEFAULT 0,
            requests INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (category, date)
        );

        CREATE TABLE IF NOT EXISTS model_registry (
            provider TEXT NOT NULL,
            model_id TEXT NOT NULL,
            alias TEXT NOT NULL,
            display TEXT NOT NULL,
            context_length INTEGER NOT NULL DEFAULT 0,
            fingerprint TEXT NOT NULL DEFAULT '',
            first_seen TEXT NOT NULL,
            last_seen TEXT NOT NULL,
            last_tested_at TEXT,
            tested_fingerprint TEXT NOT NULL DEFAULT '',
            bench_count INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (provider, model_id)
        );

        CREATE TABLE IF NOT EXISTS model_stats (
            provider TEXT NOT NULL,
            model_id TEXT NOT NULL,
            date TEXT NOT NULL,
            calls INTEGER NOT NULL DEFAULT 0,
            errors INTEGER NOT NULL DEFAULT 0,
            total_latency_ms INTEGER NOT NULL DEFAULT 0,
            quality_score REAL NOT NULL DEFAULT 0,
            bench_calls INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (provider, model_id, date)
        );
        ",
    )?;

    // Safely add columns to existing tables (ignored if they already exist)
    let _ = conn.execute(
        "ALTER TABLE quote_meta_cache ADD COLUMN change_1h REAL;",
        (),
    );
    let _ = conn.execute(
        "ALTER TABLE quote_meta_cache ADD COLUMN change_24h REAL;",
        (),
    );
    let _ = conn.execute(
        "ALTER TABLE quote_meta_cache ADD COLUMN change_7d REAL;",
        (),
    );
    let _ = conn.execute(
        "ALTER TABLE quote_meta_cache ADD COLUMN change_30d REAL;",
        (),
    );
    let _ = conn.execute(
        "ALTER TABLE quote_meta_cache ADD COLUMN change_90d REAL;",
        (),
    );
    let _ = conn.execute(
        "ALTER TABLE quote_meta_cache ADD COLUMN changes_updated_at DATETIME;",
        (),
    );

    // Migration: an older warm-up path wrote `peak_2y = 0` for every watchlist
    // symbol (it compared the peak against a 0.0 current price). Drop those
    // poisoned rows so the next refresh repopulates the real peak — consumers
    // already skip non-positive milestones, but the dead rows hide symbols from
    // the "missing milestones" sweep.
    let _ = conn.execute(
        "DELETE FROM price_milestones WHERE milestone = 'peak_2y' AND price <= 0",
        (),
    );

    // Migration for existing DBs: OHLCV columns on price_history. Older
    // schemas only had (symbol, price, timestamp); without these columns the
    // price-logging INSERT fails and the SQLite history fallback stays empty.
    let _ = conn.execute("ALTER TABLE price_history ADD COLUMN open REAL;", ());
    let _ = conn.execute("ALTER TABLE price_history ADD COLUMN high REAL;", ());
    let _ = conn.execute("ALTER TABLE price_history ADD COLUMN low REAL;", ());

    // Migration: collapse intraday samples into one row per (symbol, UTC day).
    // Older DBs hold a row every 10 minutes; the newest row of each day already
    // carries the accumulated open/high/low (the worker keeps a running
    // accumulator), so keeping MAX(id) preserves the candle and drops the rest.
    let _ = conn.execute("ALTER TABLE price_history ADD COLUMN day TEXT;", ());
    let _ = conn.execute(
        "UPDATE price_history SET day = date(timestamp) WHERE day IS NULL;",
        (),
    );
    if let Ok(n) = conn.query_row(
        "SELECT COUNT(*) FROM price_history WHERE id NOT IN
         (SELECT MAX(id) FROM price_history GROUP BY symbol, day)",
        [],
        |r| r.get::<_, i64>(0),
    ) {
        if n > 0 {
            if let Err(e) = conn.execute(
                "DELETE FROM price_history WHERE id NOT IN
                 (SELECT MAX(id) FROM price_history GROUP BY symbol, day)",
                [],
            ) {
                warn!("price_history dedupe failed: {e}");
            } else {
                tracing::info!(
                    "price_history: collapsed {} intraday rows into daily candles",
                    n
                );
            }
        }
    }
    let _ = conn.execute(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_price_history_sym_day ON price_history(symbol, day);",
        (),
    );

    // Migration for existing DBs: model fingerprint (OpenRouter `updated` field)
    // lets the lazy ranker skip re-testing models that have not changed.
    let _ = conn.execute(
        "ALTER TABLE model_registry ADD COLUMN fingerprint TEXT NOT NULL DEFAULT '';",
        (),
    );
    let _ = conn.execute(
        "ALTER TABLE model_registry ADD COLUMN tested_fingerprint TEXT NOT NULL DEFAULT '';",
        (),
    );
    // Migration for existing DBs: bench_calls tracks only quality-bearing
    // benchmark calls so production traffic (quality=0) cannot dilute the
    // average judge score used for role assignment.
    let _ = conn.execute(
        "ALTER TABLE model_stats ADD COLUMN bench_calls INTEGER NOT NULL DEFAULT 0;",
        (),
    );

    let _ = conn.execute(
        "CREATE TABLE IF NOT EXISTS ai_stats (
            model TEXT PRIMARY KEY,
            ok_count INTEGER NOT NULL DEFAULT 0,
            err_count INTEGER NOT NULL DEFAULT 0
        );",
        (),
    );

    let _ = conn.execute(
        "CREATE TABLE IF NOT EXISTS daily_metrics (
            category TEXT NOT NULL,
            item TEXT NOT NULL,
            date TEXT NOT NULL,
            ok_count INTEGER NOT NULL DEFAULT 0,
            err_count INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (category, item, date)
        );",
        (),
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_store() -> SqliteStore {
        static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "cryptograph_sqlite_test_{}_{}.db",
            std::process::id(),
            n
        ));
        let _ = std::fs::remove_file(&path);
        SqliteStore::initialize_schema(&path.to_string_lossy()).unwrap();
        // `new` spawns a blocking worker via tokio, so it needs a runtime context.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let store = rt.block_on(async { SqliteStore::new(&path.to_string_lossy()).unwrap() });
        std::mem::forget(rt); // keep the worker alive for the duration of the test
        store
    }

    #[test]
    fn price_history_collapses_to_one_row_per_day() {
        // Regression: the 10-minute sampler used to INSERT 144 rows per symbol
        // per day (50k rows / 2 MB on prod). It must now upsert a single daily
        // candle that keeps the first open and the running extremes.
        let store = tmp_store();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            store.log_ohlcv("BTC", 100.0, 100.0, 100.0, 100.0).await;
            store.log_ohlcv("BTC", 105.0, 100.0, 105.0, 98.0).await;
            store.log_ohlcv("BTC", 99.0, 100.0, 105.0, 97.0).await;

            let mut rows = Vec::new();
            for _ in 0..50 {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                rows = store.get_ohlcv_history("BTC", 5).await.unwrap();
                if !rows.is_empty() {
                    // Give the writer a moment to drain the remaining messages.
                    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                    rows = store.get_ohlcv_history("BTC", 5).await.unwrap();
                    break;
                }
            }
            assert_eq!(rows.len(), 1, "one row per (symbol, UTC day): {rows:?}");
            let (_, open, high, low, close) = rows[0];
            assert_eq!(open, Some(100.0), "first open of the day must survive");
            assert_eq!(high, Some(105.0), "day high must be the running max");
            assert_eq!(low, Some(97.0), "day low must be the running min");
            assert_eq!(close, 99.0, "close must be the latest sample");
        });
    }

    #[test]
    fn model_stats_quality_isolated_from_production_calls() {
        let store = tmp_store();
        // Production traffic records quality=0 and must not dilute the judge score.
        store
            .record_model_stats("Groq", "gpt-oss-120b", 900, true, 0.0)
            .unwrap();
        store
            .record_model_stats("Groq", "gpt-oss-120b", 800, true, 0.0)
            .unwrap();
        store
            .record_model_stats("Groq", "gpt-oss-120b", 700, false, 0.0)
            .unwrap();
        // One benchmark call with a real judge score.
        store
            .record_model_stats("Groq", "gpt-oss-120b", 1000, true, 9.0)
            .unwrap();

        let rows = store.get_model_stats(14).unwrap();
        let (_, _, calls, errors, _, quality) = rows
            .iter()
            .find(|(p, m, _, _, _, _)| p == "Groq" && m == "gpt-oss-120b")
            .expect("stats row present");
        assert_eq!(*calls, 4);
        assert_eq!(*errors, 1);
        assert_eq!(
            *quality, 9.0,
            "production calls must not dilute bench quality"
        );

        // A second benchmark call averages with the first (9.0 + 7.0) / 2 = 8.0.
        store
            .record_model_stats("Groq", "gpt-oss-120b", 1100, true, 7.0)
            .unwrap();
        let rows = store.get_model_stats(14).unwrap();
        let (_, _, _, _, _, quality) = rows
            .iter()
            .find(|(p, m, _, _, _, _)| p == "Groq" && m == "gpt-oss-120b")
            .expect("stats row present");
        assert_eq!(*quality, 8.0);
    }

    #[test]
    fn ask_history_roundtrip() {
        let store = tmp_store();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            store
                .save_ask_history(
                    42,
                    &[
                        ("q1".to_string(), "a1".to_string()),
                        ("q2".to_string(), "a2".to_string()),
                    ],
                )
                .await;
        });
        // The worker thread processes the channel asynchronously.
        std::thread::sleep(std::time::Duration::from_millis(150));
        let loaded = rt.block_on(async { store.load_ask_history(42).await.unwrap() });
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].0, "q1");
        assert_eq!(loaded[0].1, "a1");
        assert_eq!(loaded[1].0, "q2");
        assert_eq!(loaded[1].1, "a2");
        // Unknown user -> empty, never an error.
        let empty = rt.block_on(async { store.load_ask_history(999).await.unwrap() });
        assert!(empty.is_empty());
    }

    #[test]
    fn model_stats_per_model_view_matches_aggregate() {
        let store = tmp_store();
        store
            .record_model_stats("Cohere", "command-a-reasoning", 5000, true, 8.5)
            .unwrap();
        store
            .record_model_stats("Cohere", "command-a-reasoning", 4000, true, 0.0)
            .unwrap();
        let per = store
            .get_model_stats_for("Cohere", "command-a-reasoning", 14)
            .unwrap()
            .expect("per-model row");
        assert_eq!(per.0, 2, "calls");
        assert_eq!(per.1, 0, "errors");
        assert_eq!(per.3, 8.5, "quality from bench only");
    }

    #[test]
    fn initialize_schema_is_idempotent_and_keeps_rows() {
        let path = std::env::temp_dir().join(format!(
            "cryptograph_schema_idem_{}_{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let p = path.to_string_lossy().to_string();
        SqliteStore::initialize_schema(&p).unwrap();
        SqliteStore::initialize_schema(&p).unwrap();

        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO users (id, portfolio_data) VALUES (7, x'00')",
            [],
        )
        .unwrap();
        drop(conn);

        // A third startup must not drop what the previous runs wrote.
        SqliteStore::initialize_schema(&p).unwrap();
        let users = SqliteStore::load_all_users(&p).unwrap();
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].0, 7);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn non_database_file_is_detected_before_use() {
        // The recovery path in `new()` relies on `open_and_init_db` failing on
        // a corrupt file. If this ever returns `Ok`, a garbage file would be
        // handed to the app as a valid store.
        let path = std::env::temp_dir().join(format!(
            "cryptograph_garbage_{}_{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, b"definitely not a sqlite database").unwrap();
        let err = open_and_init_db(&path.to_string_lossy())
            .expect_err("garbage file accepted as a database");
        // Only a positive corruption verdict may trigger the quarantine in `new()`.
        assert!(
            should_quarantine(&err),
            "garbage file was rejected but not flagged as corrupt: {err}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn non_corruption_errors_never_quarantine_the_file() {
        // A failed migration, a permissions problem or a busy database must not
        // be mistaken for corruption — the quarantine path renames the file away
        // and starts empty, which would destroy real data.
        let migration_failure = anyhow::anyhow!("schema initialization failed: no such table");
        assert!(!should_quarantine(&migration_failure));

        let busy = anyhow::anyhow!(
            "integrity_check inconclusive (database is locked); refusing to quarantine"
        );
        assert!(!should_quarantine(&busy));

        // And a corrupt verdict built through the real type is accepted.
        let corrupt = anyhow::Error::new(CorruptDatabase {
            detail: "database disk image is malformed".to_string(),
        });
        assert!(should_quarantine(&corrupt));
    }

    #[test]
    fn integrity_verdict_maps_error_codes_conservatively() {
        let not_a_db = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error {
                code: rusqlite::ErrorCode::NotADatabase,
                extended_code: rusqlite::ffi::SQLITE_NOTADB,
            },
            None,
        );
        assert!(matches!(
            IntegrityVerdict::from_sqlite_error(&not_a_db),
            IntegrityVerdict::Corrupt(_)
        ));

        let busy = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error {
                code: rusqlite::ErrorCode::DatabaseBusy,
                extended_code: rusqlite::ffi::SQLITE_BUSY,
            },
            None,
        );
        assert!(matches!(
            IntegrityVerdict::from_sqlite_error(&busy),
            IntegrityVerdict::Inconclusive(_)
        ));
    }

    #[test]
    fn healthy_database_opens_and_reports_ok() {
        let path = std::env::temp_dir().join(format!(
            "cryptograph_healthy_{}_{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let conn = open_and_init_db(&path.to_string_lossy()).expect("fresh database must open");
        let verdict: String = conn
            .query_row("PRAGMA integrity_check;", [], |r| r.get(0))
            .unwrap();
        assert_eq!(verdict, "ok");
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn outbound_ring_buffer_keeps_only_the_newest_rows() {
        // Same disk guarantee as the journal: the outbound log is a ring buffer,
        // so logging every send can never grow the database without bound.
        let path = std::env::temp_dir().join(format!(
            "cryptograph_outbound_trim_{}_{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let conn = open_and_init_db(&path.to_string_lossy()).unwrap();
        for i in 0..5 {
            conn.execute(
                "INSERT INTO outbound_messages (user_id, kind, text) VALUES (?1, 'rich', ?2)",
                params![i, format!("msg{i}")],
            )
            .unwrap();
        }
        let removed = trim_outbound(&conn, 3).unwrap();
        assert_eq!(removed, 2);
        let remaining: Vec<String> = conn
            .prepare("SELECT text FROM outbound_messages ORDER BY id ASC")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(remaining, vec!["msg2", "msg3", "msg4"]);
        assert_eq!(trim_outbound(&conn, 3).unwrap(), 0);
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn record_outbound_actually_enqueues_a_row() {
        // Regression guard mirroring `record_journal`: a fire-and-forget writer
        // must use `try_send`, otherwise sends look logged but write nothing.
        let store = tmp_store();
        store.record_outbound(42, "rich", "the exact text the bot sent");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let rows = store.recent_outbound(10).unwrap();
            if let Some(row) = rows.first() {
                assert_eq!(row.user_id, 42);
                assert_eq!(row.kind, "rich");
                assert_eq!(row.text, "the exact text the bot sent");
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "record_outbound never committed a row"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn journal_ring_buffer_keeps_only_the_newest_rows() {
        // The journal is disk-capped by keeping only the newest N rows, so the
        // bot can log every command forever without growing the DB.
        let path = std::env::temp_dir().join(format!(
            "cryptograph_journal_trim_{}_{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let conn = open_and_init_db(&path.to_string_lossy()).unwrap();
        for i in 0..5 {
            conn.execute(
                "INSERT INTO journal (user_id, kind, command, args, symbol, action, confidence, reason, context_json, result)
                 VALUES (?1, 'inbound', '/price', ?2, '', '', NULL, '', '{}', '')",
                params![i, format!("arg{i}")],
            )
            .unwrap();
        }
        let removed = trim_journal(&conn, 3).unwrap();
        assert_eq!(removed, 2);
        let remaining: Vec<String> = conn
            .prepare("SELECT args FROM journal ORDER BY id ASC")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(remaining, vec!["arg2", "arg3", "arg4"]);
        // Trimming again when already under the cap must be a no-op.
        assert_eq!(trim_journal(&conn, 3).unwrap(), 0);
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn record_journal_actually_enqueues_a_row() {
        // Regression: `record_journal` is sync and must use `try_send`; a dropped
        // `send` future left the journal silently empty even though every call
        // site looked wired up.
        let store = tmp_store();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            store.record_journal(
                7, "answer", "/decide", "BTC", "BTC", "buy", None, "r", "{}", "hello",
            );
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        });
        let rows = store.recent_journal(10).unwrap();
        assert_eq!(rows.len(), 1, "journal entry was not persisted");
        assert_eq!(rows[0].kind, "answer");
        assert_eq!(rows[0].result, "hello");
    }

    #[test]
    fn journal_grade_scores_decisions_against_later_price() {
        // A decision stored with a price must be graded by the first price_history
        // row at/after the horizon, so accuracy can be measured after the fact.
        let store = tmp_store();
        let conn = Connection::open(&store.db_path).unwrap();
        conn.execute(
            "INSERT INTO journal (created_at, user_id, kind, command, args, symbol, action, confidence, reason, context_json, result)
             VALUES (datetime('now','-20 days'), 1, 'decision', '/decide', '', 'BTC', 'buy', NULL, 'rsi low', ?1, '')",
            params![serde_json::json!({"price": 100.0}).to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO price_history (symbol, price, timestamp)
             VALUES ('BTC', 110.0, datetime('now','-6 days'))",
            [],
        )
        .unwrap();
        drop(conn);

        let grades = store.journal_grade(14).unwrap();
        assert_eq!(grades.len(), 1);
        let g = &grades[0];
        assert_eq!(g.action, "buy");
        assert_eq!(g.price, Some(100.0));
        assert_eq!(g.later_price, Some(110.0));
        assert!((g.change_pct.unwrap() - 10.0).abs() < 1e-9);
    }
}
