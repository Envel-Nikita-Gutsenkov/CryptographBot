use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// Hard monthly budget for the CommandCode provider.
///
/// CommandCode serves the high-priority DeepSeek V4.1 Flash model used for
/// `/ask` and `/patch` (see [`super::commandcode`]). The budget caps both the
/// request count **and** the token count per calendar month, exactly like
/// [`super::deepseek_budget::DeepSeekBudget`]. The public Go subscription allows
/// 10M tokens/month (input + output + reasoning + cached), so that is the
/// default; `COMMANDCODE_MONTHLY_TOKEN_BUDGET` overrides it.
///
/// Guarantees:
/// - **Never exceeds the caps**: a request slot and a conservative token
///   estimate are reserved atomically with `fetch_add` + rollback, so parallel
///   callers cannot overshoot without a lock (a lock held across a long request
///   would starve the pipeline).
/// - **Survives SQLite failures**: counters are mirrored in RAM. If the DB is
///   unavailable, the RAM copy stays authoritative for the rest of the month
///   (and is re-synced from the DB on the next month / restart if it recovers).
pub struct CommandCodeBudget {
    /// Weak handle so short-lived CLI processes can drop the store (and its
    /// SQLite worker thread) and exit cleanly; the long-running bot keeps the
    /// Arc alive, so upgrades always succeed there.
    db: Mutex<Option<std::sync::Weak<crate::db::sqlite::SqliteStore>>>,
    /// Current calendar month as YYYYMM (counters below belong to it).
    month: AtomicI64,
    tokens_used: AtomicI64,
    requests_used: AtomicI64,
    /// Sticky flag: once DB ops fail, keep counting purely in RAM this month.
    db_failed: AtomicBool,
    /// Unix second of the last DB hydration; throttles `refresh()` so the hot
    /// path never does a SQLite read (and never needs a call lock).
    last_refresh: AtomicI64,
}

static INSTANCE: OnceLock<CommandCodeBudget> = OnceLock::new();

impl CommandCodeBudget {
    pub fn instance() -> &'static Self {
        INSTANCE.get_or_init(|| Self {
            db: Mutex::new(None),
            month: AtomicI64::new(0),
            tokens_used: AtomicI64::new(0),
            requests_used: AtomicI64::new(0),
            db_failed: AtomicBool::new(false),
            last_refresh: AtomicI64::new(0),
        })
    }

    /// Wire up the SQLite handle at startup. If `None` is passed (no DB
    /// available), the budget is enforced purely in RAM.
    pub fn init(&self, db: Option<Arc<crate::db::sqlite::SqliteStore>>) {
        *self.db.lock().unwrap() = db.map(|d| Arc::downgrade(&d));
        self.refresh();
    }

    fn month_now() -> i64 {
        chrono::Utc::now()
            .format("%Y%m")
            .to_string()
            .parse()
            .unwrap_or(0)
    }

    /// Re-sync RAM counters: resets on month rollover, hydrates from DB
    /// otherwise. Hydration is throttled and uses `fetch_max`, so a concurrent
    /// `reserve` can never have its increments rolled back by a stale DB read.
    fn refresh(&self) {
        let m = Self::month_now();
        if self.month.swap(m, Ordering::SeqCst) != m {
            self.tokens_used.store(0, Ordering::SeqCst);
            self.requests_used.store(0, Ordering::SeqCst);
            self.db_failed.store(false, Ordering::SeqCst);
            self.last_refresh.store(0, Ordering::SeqCst);
        }
        if self.db_failed.load(Ordering::SeqCst) {
            return;
        }
        let now = chrono::Utc::now().timestamp();
        let last = self.last_refresh.load(Ordering::SeqCst);
        if now.saturating_sub(last) < 30 {
            return;
        }
        self.last_refresh.store(now, Ordering::SeqCst);
        let db = self.db.lock().unwrap().clone();
        if let Some(weak) = db {
            if let Some(store) = weak.upgrade() {
                match store.get_monthly_usage("commandcode") {
                    Ok((t, r)) => {
                        self.tokens_used.fetch_max(t, Ordering::SeqCst);
                        self.requests_used.fetch_max(r, Ordering::SeqCst);
                    }
                    Err(e) => {
                        tracing::warn!(
                            "CommandCode budget: DB read failed, keeping RAM copy: {}",
                            e
                        );
                        self.db_failed.store(true, Ordering::SeqCst);
                    }
                }
            }
        }
    }

    fn token_budget() -> i64 {
        std::env::var("COMMANDCODE_MONTHLY_TOKEN_BUDGET")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(10_000_000)
    }

    fn req_budget() -> i64 {
        std::env::var("COMMANDCODE_MONTHLY_REQ_BUDGET")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(500)
    }

    /// Atomically reserve one request slot plus a conservative token estimate.
    /// Returns the reserved estimate, which [`Self::settle`] must release.
    /// Safe to call from parallel tasks: no lock, and both caps are enforced
    /// with fetch_add + rollback, so the month can never overshoot.
    pub fn reserve(&self, prompt: &str) -> Result<i64, String> {
        self.refresh();

        // Conservative upper bound for the whole call: prompt tokens (chars/2 is
        // an upper bound even for Cyrillic), max output tokens, plus margin.
        let est = (prompt.len() as i64 / 2) + 8192 + 1024;
        let after_t = self.tokens_used.fetch_add(est, Ordering::SeqCst) + est;
        if after_t > Self::token_budget() {
            self.tokens_used.fetch_sub(est, Ordering::SeqCst);
            return Err(format!(
                "monthly token budget would be exceeded ({} + ~{} > {})",
                after_t - est,
                est,
                Self::token_budget()
            ));
        }

        let used_r = self.requests_used.fetch_add(1, Ordering::SeqCst) + 1;
        if used_r > Self::req_budget() {
            self.requests_used.fetch_sub(1, Ordering::SeqCst);
            self.tokens_used.fetch_sub(est, Ordering::SeqCst);
            return Err(format!(
                "monthly request budget exceeded ({} / {})",
                used_r - 1,
                Self::req_budget()
            ));
        }
        Ok(est)
    }

    /// Release the reservation from [`Self::reserve`] and commit the actual usage.
    pub fn settle(&self, reserved: i64, tokens: i64) {
        let t = tokens.max(1);
        self.tokens_used.fetch_sub(reserved, Ordering::SeqCst);
        self.tokens_used.fetch_add(t, Ordering::SeqCst);
        if self.db_failed.load(Ordering::SeqCst) {
            return;
        }
        let db = self.db.lock().unwrap().clone();
        if let Some(weak) = db {
            if let Some(store) = weak.upgrade() {
                if let Err(e) = store.add_monthly_usage("commandcode", t) {
                    tracing::warn!(
                        "CommandCode budget: DB write failed, RAM copy stays authoritative: {}",
                        e
                    );
                    self.db_failed.store(true, Ordering::SeqCst);
                }
            }
        }
    }

    /// Release a reservation for a request that never produced tokens (network
    /// error, unsupported endpoint, budget rejection downstream). The request
    /// slot is kept: a call was still attempted.
    pub fn cancel(&self, reserved: i64) {
        self.tokens_used
            .fetch_sub(reserved.max(0), Ordering::SeqCst);
    }

    /// Record per-model daily usage for the /stats report (best-effort, non-critical).
    pub fn record_daily(&self, model: &str, tokens: i64) {
        if self.db_failed.load(Ordering::SeqCst) {
            return;
        }
        let db = self.db.lock().unwrap().clone();
        if let Some(weak) = db {
            if let Some(store) = weak.upgrade() {
                let _ = store.record_paid_usage(model, tokens.max(1));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The tests mutate COMMANDCODE_* env vars; serialize so they cannot race.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn reset(b: &CommandCodeBudget) {
        b.month.store(0, Ordering::SeqCst);
        b.tokens_used.store(0, Ordering::SeqCst);
        b.requests_used.store(0, Ordering::SeqCst);
        b.db_failed.store(false, Ordering::SeqCst);
    }

    #[test]
    fn default_token_budget_is_ten_million() {
        let _g = ENV_LOCK.lock().unwrap();
        std::env::remove_var("COMMANDCODE_MONTHLY_TOKEN_BUDGET");
        assert_eq!(CommandCodeBudget::token_budget(), 10_000_000);
    }

    #[test]
    fn reserve_enforces_request_cap() {
        let _g = ENV_LOCK.lock().unwrap();
        std::env::set_var("COMMANDCODE_MONTHLY_REQ_BUDGET", "3");
        std::env::set_var("COMMANDCODE_MONTHLY_TOKEN_BUDGET", "100000000");
        let b = CommandCodeBudget::instance();
        reset(b);
        for _ in 0..3 {
            assert!(b.reserve("hi").is_ok());
        }
        let err = b.reserve("hi").expect_err("4th request must be rejected");
        assert!(err.contains("request budget exceeded"), "err = {err}");
        std::env::remove_var("COMMANDCODE_MONTHLY_REQ_BUDGET");
        std::env::remove_var("COMMANDCODE_MONTHLY_TOKEN_BUDGET");
    }

    #[test]
    fn reserve_enforces_token_cap() {
        let _g = ENV_LOCK.lock().unwrap();
        std::env::set_var("COMMANDCODE_MONTHLY_REQ_BUDGET", "1000");
        // A tiny token cap: the conservative estimate (~9k tokens) blows it at once.
        std::env::set_var("COMMANDCODE_MONTHLY_TOKEN_BUDGET", "100");
        let b = CommandCodeBudget::instance();
        reset(b);
        let err = b.reserve("hello").expect_err("must exceed token cap");
        assert!(err.contains("token budget"), "err = {err}");
        std::env::remove_var("COMMANDCODE_MONTHLY_REQ_BUDGET");
        std::env::remove_var("COMMANDCODE_MONTHLY_TOKEN_BUDGET");
    }

    #[test]
    fn settle_persists_monthly_usage_to_sqlite() {
        let _g = ENV_LOCK.lock().unwrap();
        let path = std::env::temp_dir().join(format!(
            "cryptograph_commandcode_budget_{}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        crate::db::sqlite::SqliteStore::initialize_schema(&path.to_string_lossy()).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let store = Arc::new(
            rt.block_on(async {
                crate::db::sqlite::SqliteStore::new(&path.to_string_lossy()).unwrap()
            }),
        );
        std::mem::forget(rt); // keep the store worker's runtime alive

        let b = CommandCodeBudget::instance();
        reset(b);
        b.init(Some(store.clone()));
        let reserved = b.reserve("hello").unwrap();
        b.settle(reserved, 12345);

        let (tokens, requests) = store.get_monthly_usage("commandcode").unwrap();
        assert_eq!(tokens, 12345);
        assert_eq!(requests, 1);

        b.init(None);
        let _ = std::fs::remove_file(&path);
    }
}
