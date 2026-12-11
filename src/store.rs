//! Permanent history: one SQLite database (`tvscan.db`) in the data folder.
//!
//! * `events` is append-only (triggers refuse UPDATE and DELETE): every algo log line, trade,
//!   agent note, model training, backtest and config change, with its data as JSON.
//! * `bars` archives every price bar tvscan downloads, so training data keeps growing past
//!   what the data source still serves (e.g. Yahoo's 60 days of 5-minute bars).
//! * `ai_calls` records every AI request: model, tokens, estimated cost, question and answer.
//! * `ai_cache` holds recent AI answers so an identical question is not paid for twice.
//!
//! Writes are best-effort: a history failure never stops trading.

use anyhow::{Context, Result};
pub use rusqlite;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub const DB_FILE: &str = "tvscan.db";

const SCHEMA: &str = "
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
CREATE TABLE IF NOT EXISTS events (
    id     INTEGER PRIMARY KEY,
    ts     INTEGER NOT NULL,
    kind   TEXT NOT NULL,
    market TEXT NOT NULL DEFAULT '',
    symbol TEXT NOT NULL DEFAULT '',
    data   TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS events_kind_ts ON events(kind, ts);
CREATE INDEX IF NOT EXISTS events_symbol_ts ON events(symbol, ts);
CREATE TRIGGER IF NOT EXISTS events_no_update BEFORE UPDATE ON events
    BEGIN SELECT RAISE(ABORT, 'history is append-only'); END;
CREATE TRIGGER IF NOT EXISTS events_no_delete BEFORE DELETE ON events
    BEGIN SELECT RAISE(ABORT, 'history is append-only'); END;
CREATE TABLE IF NOT EXISTS bars (
    symbol TEXT NOT NULL,
    tf     TEXT NOT NULL,
    t      INTEGER NOT NULL,
    o REAL NOT NULL, h REAL NOT NULL, l REAL NOT NULL, c REAL NOT NULL, v REAL NOT NULL,
    PRIMARY KEY (symbol, tf, t)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS ai_calls (
    id            INTEGER PRIMARY KEY,
    ts            INTEGER NOT NULL,
    purpose       TEXT NOT NULL,
    provider      TEXT NOT NULL,
    model         TEXT NOT NULL,
    input_tokens  INTEGER NOT NULL,
    output_tokens INTEGER NOT NULL,
    cache_read    INTEGER NOT NULL,
    cache_write   INTEGER NOT NULL,
    web_searches  INTEGER NOT NULL,
    cost_usd      REAL NOT NULL,
    cached        INTEGER NOT NULL,
    question      TEXT NOT NULL,
    answer        TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS ai_calls_ts ON ai_calls(ts);
CREATE TRIGGER IF NOT EXISTS ai_calls_no_update BEFORE UPDATE ON ai_calls
    BEGIN SELECT RAISE(ABORT, 'history is append-only'); END;
CREATE TRIGGER IF NOT EXISTS ai_calls_no_delete BEFORE DELETE ON ai_calls
    BEGIN SELECT RAISE(ABORT, 'history is append-only'); END;
CREATE TABLE IF NOT EXISTS ai_cache (
    key    TEXT PRIMARY KEY,
    ts     INTEGER NOT NULL,
    report TEXT NOT NULL
);
";

/// Run `f` on the shared history connection, returning its error (unlike the best-effort
/// writers above). For the user list, where a failure must be reported.
pub fn with_conn<T>(f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    let m = conn().context("the history database is unavailable")?;
    let g = m.lock().unwrap_or_else(|e| e.into_inner());
    f(&g)
}

pub fn db_path() -> Option<PathBuf> {
    crate::config::Config::data_dir().map(|d| d.join(DB_FILE))
}

pub fn open_at(path: &Path) -> Result<Connection> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let c = Connection::open(path).with_context(|| format!("could not open {}", path.display()))?;
    c.busy_timeout(std::time::Duration::from_secs(5))?;
    c.execute_batch(SCHEMA)?;
    Ok(c)
}

fn conn() -> Option<&'static Mutex<Connection>> {
    // Unit tests must never write into the real history.
    if cfg!(test) {
        return None;
    }
    static DB: OnceLock<Option<Mutex<Connection>>> = OnceLock::new();
    DB.get_or_init(|| {
        let p = db_path()?;
        match open_at(&p) {
            Ok(c) => Some(Mutex::new(c)),
            Err(e) => {
                eprintln!("tvscan: history database unavailable: {e:#}");
                None
            }
        }
    })
    .as_ref()
}

fn with<T>(f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Option<T> {
    let m = conn()?;
    let g = m.lock().unwrap_or_else(|e| e.into_inner());
    match f(&g) {
        Ok(v) => Some(v),
        Err(e) => {
            eprintln!("tvscan: history write failed: {e}");
            None
        }
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Append one event to the permanent history.
pub fn record(kind: &str, market: &str, symbol: &str, data: &Value) {
    let s = data.to_string();
    with(|c| c.execute("INSERT INTO events (ts, kind, market, symbol, data) VALUES (?1, ?2, ?3, ?4, ?5)", params![now(), kind, market, symbol, s]));
}

/// Append an event only when its data differs from the last event of the same kind and symbol
/// (for state snapshots such as agent memory, which are saved often but change rarely).
pub fn record_changed(kind: &str, market: &str, symbol: &str, data: &Value) {
    let s = data.to_string();
    let same = with(|c| {
        c.query_row("SELECT data FROM events WHERE kind = ?1 AND symbol = ?2 ORDER BY id DESC LIMIT 1", params![kind, symbol], |r| r.get::<_, String>(0))
            .optional()
    })
    .flatten()
    .is_some_and(|last| last == s);
    if !same {
        with(|c| c.execute("INSERT INTO events (ts, kind, market, symbol, data) VALUES (?1, ?2, ?3, ?4, ?5)", params![now(), kind, market, symbol, s]));
    }
}

/// Archive downloaded price bars (newer data for the same bar replaces the old one).
pub fn save_bars(symbol: &str, tf: &str, bars: &[crate::bars::Bar]) {
    with(|c| {
        // Only the new bars, plus the last few stored ones (a bar still forming gets revised).
        let last: Option<i64> = c.query_row("SELECT MAX(t) FROM bars WHERE symbol = ?1 AND tf = ?2", params![symbol, tf], |r| r.get(0))?;
        let keep_from = match last {
            Some(t) => bars.iter().rposition(|b| b.t <= t).map(|i| i.saturating_sub(3)).unwrap_or(0),
            None => 0,
        };
        let tx = c.unchecked_transaction()?;
        {
            let mut st = tx.prepare_cached("INSERT OR REPLACE INTO bars (symbol, tf, t, o, h, l, c, v) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)")?;
            for b in &bars[keep_from..] {
                st.execute(params![symbol, tf, b.t, b.o, b.h, b.l, b.c, b.v])?;
            }
        }
        tx.commit()
    });
}

/// Archived bars of one symbol and timeframe, oldest first.
pub fn load_bars(symbol: &str, tf: &str) -> Vec<crate::bars::Bar> {
    with(|c| {
        let mut st = c.prepare("SELECT t, o, h, l, c, v FROM bars WHERE symbol = ?1 AND tf = ?2 ORDER BY t")?;
        let rows = st.query_map(params![symbol, tf], |r| Ok(crate::bars::Bar { t: r.get(0)?, o: r.get(1)?, h: r.get(2)?, l: r.get(3)?, c: r.get(4)?, v: r.get(5)? }))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
    })
    .unwrap_or_default()
}

#[derive(Debug, Clone, Default)]
pub struct AiCall {
    pub purpose: String,
    pub provider: String,
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub web_searches: u64,
    pub cost_usd: f64,
    pub cached: bool,
    pub question: String,
    pub answer: String,
}

pub fn record_ai(a: &AiCall) {
    with(|c| {
        c.execute(
            "INSERT INTO ai_calls (ts, purpose, provider, model, input_tokens, output_tokens, cache_read, cache_write, web_searches, cost_usd, cached, question, answer)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                now(),
                a.purpose,
                a.provider,
                a.model,
                a.input_tokens as i64,
                a.output_tokens as i64,
                a.cache_read as i64,
                a.cache_write as i64,
                a.web_searches as i64,
                a.cost_usd,
                a.cached as i64,
                a.question,
                a.answer
            ],
        )
    });
}

/// AI spend (estimated, USD) and number of calls since `since` (unix seconds).
pub fn ai_spend_since(since: i64) -> (f64, u64) {
    with(|c| c.query_row("SELECT COALESCE(SUM(cost_usd), 0), COUNT(*) FROM ai_calls WHERE ts >= ?1 AND cached = 0", params![since], |r| Ok((r.get::<_, f64>(0)?, r.get::<_, i64>(1)? as u64))))
        .unwrap_or((0.0, 0))
}

/// AI spend since local midnight.
pub fn ai_spend_today() -> (f64, u64) {
    let midnight = chrono::Local::now().date_naive().and_hms_opt(0, 0, 0).and_then(|d| d.and_local_timezone(chrono::Local).single()).map(|d| d.timestamp()).unwrap_or(0);
    ai_spend_since(midnight)
}

pub fn ai_cache_get(key: &str, max_age_s: i64) -> Option<String> {
    with(|c| c.query_row("SELECT report FROM ai_cache WHERE key = ?1 AND ts >= ?2", params![key, now() - max_age_s], |r| r.get::<_, String>(0)).optional()).flatten()
}

pub fn ai_cache_put(key: &str, report: &str) {
    with(|c| {
        c.execute("INSERT OR REPLACE INTO ai_cache (key, ts, report) VALUES (?1, ?2, ?3)", params![key, now(), report])?;
        // Keep the cache small: answers older than two days are never reused.
        c.execute("DELETE FROM ai_cache WHERE ts < ?1", params![now() - 2 * 86_400])
    });
}

/// Row counts per table and per event kind, for `tvscan history`.
pub fn summary() -> Result<Vec<(String, i64)>> {
    let p = db_path().context("no home directory")?;
    let c = open_at(&p)?;
    let mut out = vec![];
    for t in ["events", "bars", "ai_calls"] {
        out.push((t.to_string(), c.query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get(0))?));
    }
    let mut st = c.prepare("SELECT kind, COUNT(*) FROM events GROUP BY kind ORDER BY kind")?;
    for r in st.query_map([], |r| Ok((format!("  {}", r.get::<_, String>(0)?), r.get::<_, i64>(1)?)))? {
        out.push(r?);
    }
    Ok(out)
}

/// A consistent copy of the live database (safe while tvscan is running).
pub fn snapshot_to(dest: &Path) -> Result<()> {
    let p = db_path().context("no home directory")?;
    let src = open_at(&p)?;
    let mut dst = Connection::open(dest)?;
    let b = rusqlite::backup::Backup::new(&src, &mut dst)?;
    b.run_to_completion(256, std::time::Duration::from_millis(5), None)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_are_append_only() {
        let dir = std::env::temp_dir().join(format!("tvscan-store-{}", std::process::id()));
        let c = open_at(&dir.join("t.db")).unwrap();
        c.execute("INSERT INTO events (ts, kind, data) VALUES (1, 'x', '{}')", []).unwrap();
        assert!(c.execute("UPDATE events SET kind = 'y'", []).is_err());
        assert!(c.execute("DELETE FROM events", []).is_err());
        c.execute("INSERT INTO ai_calls (ts, purpose, provider, model, input_tokens, output_tokens, cache_read, cache_write, web_searches, cost_usd, cached, question, answer) VALUES (1,'p','a','m',1,1,0,0,0,0.5,0,'q','a')", []).unwrap();
        assert!(c.execute("DELETE FROM ai_calls", []).is_err());
        // Bars can be refreshed.
        c.execute("INSERT OR REPLACE INTO bars VALUES ('A','1d',1,1,1,1,1,1)", []).unwrap();
        c.execute("INSERT OR REPLACE INTO bars VALUES ('A','1d',1,2,2,2,2,2)", []).unwrap();
        let n: i64 = c.query_row("SELECT COUNT(*) FROM bars", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        let _ = std::fs::remove_dir_all(dir);
    }
}
