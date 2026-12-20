//! Permanent history: one SQLite database (`tvscan.db`) in the data folder.
//!
//! * `events` is append-only (triggers refuse UPDATE and DELETE): every algo log line, trade,
//!   agent note, model training, backtest and config change, with its data as JSON.
//! * `bars` archives every price bar tvscan downloads, so training data keeps growing past
//!   what the data source still serves (e.g. Yahoo's 60 days of 5-minute bars).
//! * `ai_calls` records every AI request: model, tokens, estimated cost, question and answer.
//! * `ai_cache` holds recent AI answers so an identical question is not paid for twice.
//! * `proposals` keeps every trade proposal under an immutable id (only its status changes),
//!   `outcomes` its grades per horizon, and `agent_weights` each agent's learned weight per
//!   context (role × phase × regime).
//! * `entry_features` keeps the multi-factor score's feature vector of every entry an engine
//!   sent (src/score.rs), under the id its grade is saved with in `outcomes` (horizon "trade"),
//!   so the score's weights can be learned from graded trades.
//!
//! In the desktop app one writer thread ([`start_writer`]) takes `events` rows from a channel
//! and inserts them in batches, so async code never waits on the database lock to log.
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
CREATE TABLE IF NOT EXISTS proposals (
    id      TEXT PRIMARY KEY,
    ts      INTEGER NOT NULL,
    symbol  TEXT NOT NULL,
    side    TEXT NOT NULL,
    entry   REAL NOT NULL,
    stop    REAL NOT NULL,
    target  REAL NOT NULL,
    horizon TEXT NOT NULL,
    source  TEXT NOT NULL,
    votes   TEXT NOT NULL,
    status  TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS proposals_ts ON proposals(ts);
CREATE TRIGGER IF NOT EXISTS proposals_frozen BEFORE UPDATE OF id, ts, symbol, side, entry, stop, target, horizon, source, votes ON proposals
    BEGIN SELECT RAISE(ABORT, 'a proposal is immutable (only its status changes)'); END;
CREATE TRIGGER IF NOT EXISTS proposals_no_delete BEFORE DELETE ON proposals
    BEGIN SELECT RAISE(ABORT, 'history is append-only'); END;
CREATE TABLE IF NOT EXISTS outcomes (
    proposal_id TEXT NOT NULL,
    horizon     TEXT NOT NULL,
    graded_ts   INTEGER NOT NULL,
    r           REAL NOT NULL,
    hit         INTEGER NOT NULL,
    PRIMARY KEY (proposal_id, horizon)
);
CREATE TABLE IF NOT EXISTS llm_cache (
    key     TEXT PRIMARY KEY,
    ts      INTEGER NOT NULL,
    expires INTEGER NOT NULL,
    report  TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS research_proposals (
    id        INTEGER PRIMARY KEY,
    ts        INTEGER NOT NULL,
    strategy  TEXT NOT NULL,
    kind      TEXT NOT NULL,
    change    TEXT NOT NULL,
    stats     TEXT NOT NULL,
    rationale TEXT NOT NULL,
    status    TEXT NOT NULL,
    decided   INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS research_proposals_ts ON research_proposals(ts);
CREATE TRIGGER IF NOT EXISTS research_proposals_no_delete BEFORE DELETE ON research_proposals
    BEGIN SELECT RAISE(ABORT, 'history is append-only'); END;
CREATE TABLE IF NOT EXISTS strategy_blocks (
    strategy TEXT PRIMARY KEY,
    ts       INTEGER NOT NULL,
    reason   TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS strategy_enables (
    strategy TEXT PRIMARY KEY,
    ts       INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS agent_weights (
    role    TEXT NOT NULL,
    context TEXT NOT NULL,
    w       REAL NOT NULL,
    n       INTEGER NOT NULL,
    updated INTEGER NOT NULL,
    PRIMARY KEY (role, context)
);
CREATE TABLE IF NOT EXISTS entry_features (
    id     TEXT PRIMARY KEY,
    ts     INTEGER NOT NULL,
    engine TEXT NOT NULL,
    kind   TEXT NOT NULL,
    symbol TEXT NOT NULL,
    long   INTEGER NOT NULL,
    entry  REAL NOT NULL,
    risk   REAL NOT NULL,
    score  REAL NOT NULL,
    x      TEXT NOT NULL,
    raw    TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS entry_features_kind ON entry_features(kind, ts);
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

/// Append one event to the permanent history: queued for the writer thread when it runs,
/// written at once otherwise.
pub fn record(kind: &str, market: &str, symbol: &str, data: &Value) {
    let row = EventRow { ts: now(), kind: kind.to_string(), market: market.to_string(), symbol: symbol.to_string(), data: data.to_string() };
    // No writer (CLI, tests, or it was shut down): write it here.
    let row = match WRITER.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        Some(tx) => match tx.send(row) {
            Ok(()) => return,
            Err(e) => e.0,
        },
        None => row,
    };
    with(|c| insert_events(c, std::slice::from_ref(&row)));
}

// ───────────────────────────── the writer thread ─────────────────────────────

/// One `events` row waiting to be written.
#[derive(Debug, Clone, PartialEq)]
pub struct EventRow {
    pub ts: i64,
    pub kind: String,
    pub market: String,
    pub symbol: String,
    pub data: String,
}

/// Most rows written in one transaction.
const BATCH: usize = 512;

static WRITER: Mutex<Option<std::sync::mpsc::Sender<EventRow>>> = Mutex::new(None);
static WRITER_THREAD: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);

/// Insert rows in one transaction.
pub fn insert_events(c: &Connection, rows: &[EventRow]) -> rusqlite::Result<()> {
    let tx = c.unchecked_transaction()?;
    {
        let mut st = tx.prepare_cached("INSERT INTO events (ts, kind, market, symbol, data) VALUES (?1, ?2, ?3, ?4, ?5)")?;
        for r in rows {
            st.execute(params![r.ts, r.kind, r.market, r.symbol, r.data])?;
        }
    }
    tx.commit()
}

/// A thread that hands queued rows to `sink` in batches (everything waiting, up to [`BATCH`]).
/// It ends once every sender is dropped and the queue is empty.
pub fn spawn_writer(mut sink: impl FnMut(&[EventRow]) + Send + 'static) -> (std::sync::mpsc::Sender<EventRow>, std::thread::JoinHandle<()>) {
    let (tx, rx) = std::sync::mpsc::channel::<EventRow>();
    let h = std::thread::Builder::new()
        .name("tvscan-history".into())
        .spawn(move || {
            let mut batch = Vec::with_capacity(BATCH);
            while let Ok(first) = rx.recv() {
                batch.push(first);
                while batch.len() < BATCH {
                    match rx.try_recv() {
                        Ok(r) => batch.push(r),
                        Err(_) => break,
                    }
                }
                sink(&batch);
                batch.clear();
            }
        })
        .expect("history writer thread");
    (tx, h)
}

/// Start the history writer for this process (the desktop app): from now on [`record`] only
/// queues. False when the database is unavailable (and always in unit tests) or it already runs.
pub fn start_writer() -> bool {
    let mut w = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    if w.is_some() || conn().is_none() {
        return false;
    }
    let (tx, h) = spawn_writer(|rows| {
        with(|c| Ok(insert_events_robust(c, rows)));
    });
    *w = Some(tx);
    *WRITER_THREAD.lock().unwrap_or_else(|e| e.into_inner()) = Some(h);
    true
}

/// Stop the writer: close its channel and wait until every queued row is written. Later
/// [`record`] calls write directly. Call on exit.
pub fn shutdown_writer() {
    drop(WRITER.lock().unwrap_or_else(|e| e.into_inner()).take());
    let h = WRITER_THREAD.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(h) = h {
        let _ = h.join();
    }
}

/// Insert a batch so that one bad row never loses the rest: the batch in one transaction,
/// once more if that fails (a busy database), then row by row. Returns the rows written.
pub fn insert_events_robust(c: &Connection, rows: &[EventRow]) -> usize {
    if insert_events(c, rows).is_ok() || insert_events(c, rows).is_ok() {
        return rows.len();
    }
    let mut n = 0;
    for r in rows {
        match insert_events(c, std::slice::from_ref(r)) {
            Ok(()) => n += 1,
            Err(e) => eprintln!("tvscan: history row dropped ({} {}): {e}", r.kind, r.symbol),
        }
    }
    n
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

/// Archived bars of one symbol and timeframe with `from <= t <= to` (unix seconds), oldest
/// first. Empty when the history database is unavailable.
pub fn load_bars(symbol: &str, tf: &str, from: i64, to: i64) -> Vec<crate::bars::Bar> {
    with(|c| load_bars_at(c, symbol, tf, from, to)).unwrap_or_default()
}

/// Intraday bars off their interval's grid (Yahoo's live-trade point, archived before that
/// was filtered) are left out; the rows themselves are not touched.
pub fn load_bars_at(c: &Connection, symbol: &str, tf: &str, from: i64, to: i64) -> rusqlite::Result<Vec<crate::bars::Bar>> {
    let grid = crate::bars::interval_secs(tf);
    let mut st = c.prepare_cached("SELECT t, o, h, l, c, v FROM bars WHERE symbol = ?1 AND tf = ?2 AND t >= ?3 AND t <= ?4 ORDER BY t")?;
    let rows = st.query_map(params![symbol, tf, from, to], |r| Ok(crate::bars::Bar { t: r.get(0)?, o: r.get(1)?, h: r.get(2)?, l: r.get(3)?, c: r.get(4)?, v: r.get(5)? }))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?.into_iter().filter(|b| crate::bars::on_grid(b, grid)).collect())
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

// ───────────────────────────── proposals, outcomes, agent weights ─────────────────────────────

/// A trade proposal as first made. Only `status` changes afterwards.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ProposalRow {
    pub id: String,
    pub ts: i64,
    pub symbol: String,
    pub side: String,
    pub entry: f64,
    pub stop: f64,
    pub target: f64,
    /// How long it is meant to run ("10d", "intraday").
    pub horizon: String,
    /// Who proposed it ("pool", an engine or a strategy).
    pub source: String,
    /// The votes behind it, as JSON.
    pub votes: Value,
    /// "open", "graded", "cancelled".
    pub status: String,
}

/// One proposal graded over one horizon.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct OutcomeRow {
    pub proposal_id: String,
    pub horizon: String,
    pub graded_ts: i64,
    pub r: f64,
    pub hit: bool,
}

/// A voting agent's learned weight in one context (role × phase × regime, or "all").
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AgentWeight {
    pub role: String,
    pub context: String,
    pub w: f64,
    pub n: i64,
    pub updated: i64,
}

fn proposal_of(r: &rusqlite::Row) -> rusqlite::Result<ProposalRow> {
    Ok(ProposalRow {
        id: r.get(0)?,
        ts: r.get(1)?,
        symbol: r.get(2)?,
        side: r.get(3)?,
        entry: r.get(4)?,
        stop: r.get(5)?,
        target: r.get(6)?,
        horizon: r.get(7)?,
        source: r.get(8)?,
        votes: serde_json::from_str(&r.get::<_, String>(9)?).unwrap_or(Value::Null),
        status: r.get(10)?,
    })
}

const PROPOSAL_COLS: &str = "id, ts, symbol, side, entry, stop, target, horizon, source, votes, status";

/// Save a new proposal. A proposal already saved under the same id is left as it was (false).
pub fn insert_proposal_at(c: &Connection, p: &ProposalRow) -> rusqlite::Result<bool> {
    let n = c.execute(
        "INSERT OR IGNORE INTO proposals (id, ts, symbol, side, entry, stop, target, horizon, source, votes, status) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![p.id, p.ts, p.symbol, p.side, p.entry, p.stop, p.target, p.horizon, p.source, p.votes.to_string(), p.status],
    )?;
    Ok(n == 1)
}

pub fn set_proposal_status_at(c: &Connection, id: &str, status: &str) -> rusqlite::Result<bool> {
    Ok(c.execute("UPDATE proposals SET status = ?2 WHERE id = ?1", params![id, status])? == 1)
}

pub fn proposal_at(c: &Connection, id: &str) -> rusqlite::Result<Option<ProposalRow>> {
    c.query_row(&format!("SELECT {PROPOSAL_COLS} FROM proposals WHERE id = ?1"), params![id], proposal_of).optional()
}

/// Proposals made at or after `since` (unix seconds), oldest first.
pub fn proposals_since_at(c: &Connection, since: i64) -> rusqlite::Result<Vec<ProposalRow>> {
    let mut st = c.prepare(&format!("SELECT {PROPOSAL_COLS} FROM proposals WHERE ts >= ?1 ORDER BY ts, id"))?;
    let rows = st.query_map(params![since], proposal_of)?;
    rows.collect()
}

/// Save a grade. A proposal is graded once per horizon (a second grade is ignored: false).
pub fn insert_outcome_at(c: &Connection, o: &OutcomeRow) -> rusqlite::Result<bool> {
    let n = c.execute(
        "INSERT OR IGNORE INTO outcomes (proposal_id, horizon, graded_ts, r, hit) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![o.proposal_id, o.horizon, o.graded_ts, o.r, o.hit as i64],
    )?;
    Ok(n == 1)
}

pub fn outcomes_for_at(c: &Connection, proposal_id: &str) -> rusqlite::Result<Vec<OutcomeRow>> {
    let mut st = c.prepare("SELECT proposal_id, horizon, graded_ts, r, hit FROM outcomes WHERE proposal_id = ?1 ORDER BY horizon")?;
    let rows = st.query_map(params![proposal_id], |r| Ok(OutcomeRow { proposal_id: r.get(0)?, horizon: r.get(1)?, graded_ts: r.get(2)?, r: r.get(3)?, hit: r.get::<_, i64>(4)? != 0 }))?;
    rows.collect()
}

/// Set an agent's weight in a context (replacing the previous value).
pub fn set_weight_at(c: &Connection, w: &AgentWeight) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO agent_weights (role, context, w, n, updated) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(role, context) DO UPDATE SET w = excluded.w, n = excluded.n, updated = excluded.updated",
        params![w.role, w.context, w.w, w.n, w.updated],
    )?;
    Ok(())
}

/// Every stored weight, by role then context.
pub fn weights_at(c: &Connection) -> rusqlite::Result<Vec<AgentWeight>> {
    let mut st = c.prepare("SELECT role, context, w, n, updated FROM agent_weights ORDER BY role, context")?;
    let rows = st.query_map([], |r| Ok(AgentWeight { role: r.get(0)?, context: r.get(1)?, w: r.get(2)?, n: r.get(3)?, updated: r.get(4)? }))?;
    rows.collect()
}

/// [`insert_proposal_at`] on the history database (best-effort).
pub fn insert_proposal(p: &ProposalRow) -> bool {
    with(|c| insert_proposal_at(c, p)).unwrap_or(false)
}

pub fn set_proposal_status(id: &str, status: &str) -> bool {
    with(|c| set_proposal_status_at(c, id, status)).unwrap_or(false)
}

pub fn proposals_since(since: i64) -> Vec<ProposalRow> {
    with(|c| proposals_since_at(c, since)).unwrap_or_default()
}

pub fn insert_outcome(o: &OutcomeRow) -> bool {
    with(|c| insert_outcome_at(c, o)).unwrap_or(false)
}

/// Grades made at or after `since` (unix seconds), oldest first.
pub fn outcomes_since(since: i64) -> Vec<OutcomeRow> {
    with(|c| {
        let mut st = c.prepare("SELECT proposal_id, horizon, graded_ts, r, hit FROM outcomes WHERE graded_ts >= ?1 ORDER BY graded_ts")?;
        let rows = st.query_map(params![since], |r| Ok(OutcomeRow { proposal_id: r.get(0)?, horizon: r.get(1)?, graded_ts: r.get(2)?, r: r.get(3)?, hit: r.get::<_, i64>(4)? != 0 }))?;
        rows.collect()
    })
    .unwrap_or_default()
}

pub fn set_weight(w: &AgentWeight) {
    with(|c| set_weight_at(c, w));
}

pub fn weights() -> Vec<AgentWeight> {
    with(weights_at).unwrap_or_default()
}

// ───────────────────────────── entry features (src/score.rs) ─────────────────────────────

/// The score's view of one entry an engine sent.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct EntryFeatures {
    /// The id its grade is saved under in `outcomes` (horizon [`TRADE_HORIZON`]).
    pub id: String,
    pub ts: i64,
    /// "daytrader" or "algo".
    pub engine: String,
    /// The setup kind the weights are learned per ("daytrader:orb", "algo:orb_1h").
    pub kind: String,
    pub symbol: String,
    pub long: bool,
    /// Expected entry price and the risk per share (entry to stop) when it was sent.
    pub entry: f64,
    pub risk: f64,
    pub score: f64,
    /// The encoded feature vector (missing features as null), as JSON.
    pub x: Value,
    /// The raw readings behind it, as JSON.
    pub raw: Value,
}

/// The `outcomes` horizon an engine trade is graded under.
pub const TRADE_HORIZON: &str = "trade";

pub fn insert_entry_features_at(c: &Connection, f: &EntryFeatures) -> rusqlite::Result<bool> {
    let n = c.execute(
        "INSERT OR IGNORE INTO entry_features (id, ts, engine, kind, symbol, long, entry, risk, score, x, raw) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![f.id, f.ts, f.engine, f.kind, f.symbol, f.long as i64, f.entry, f.risk, f.score, f.x.to_string(), f.raw.to_string()],
    )?;
    Ok(n == 1)
}

/// Grade an entry by its R (hit = R > 0). Once per id; false when already graded.
pub fn grade_entry_at(c: &Connection, id: &str, r: f64, now: i64) -> rusqlite::Result<bool> {
    if !r.is_finite() {
        return Ok(false);
    }
    insert_outcome_at(c, &OutcomeRow { proposal_id: id.to_string(), horizon: TRADE_HORIZON.into(), graded_ts: now, r, hit: r > 0.0 })
}

/// Grade an entry from its average entry and exit prices, with the risk per share stored at
/// entry. False when the entry has no stored features or a zero risk.
pub fn grade_entry_px_at(c: &Connection, id: &str, entry: f64, exit: f64, now: i64) -> rusqlite::Result<bool> {
    let row: Option<(i64, f64)> = c.query_row("SELECT long, risk FROM entry_features WHERE id = ?1", params![id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    match row {
        Some((long, risk)) if risk > 0.0 && entry > 0.0 && exit > 0.0 => {
            let dir = if long != 0 { 1.0 } else { -1.0 };
            grade_entry_at(c, id, (exit - entry) * dir / risk, now)
        }
        _ => Ok(false),
    }
}

/// Every graded entry: (kind, encoded features as JSON, R), oldest first.
pub fn graded_entries_at(c: &Connection) -> rusqlite::Result<Vec<(String, Value, f64)>> {
    let mut st = c.prepare("SELECT f.kind, f.x, o.r FROM entry_features f JOIN outcomes o ON o.proposal_id = f.id AND o.horizon = ?1 ORDER BY f.ts")?;
    let rows = st.query_map(params![TRADE_HORIZON], |r| Ok((r.get::<_, String>(0)?, serde_json::from_str(&r.get::<_, String>(1)?).unwrap_or(Value::Null), r.get::<_, f64>(2)?)))?;
    rows.collect()
}

/// The encoded feature vectors of a kind's latest `limit` scored entries, newest first.
pub fn recent_entry_x_at(c: &Connection, kind: &str, limit: usize) -> rusqlite::Result<Vec<Value>> {
    let mut st = c.prepare("SELECT x FROM entry_features WHERE kind = ?1 ORDER BY ts DESC LIMIT ?2")?;
    let rows = st.query_map(params![kind, limit as i64], |r| Ok(serde_json::from_str(&r.get::<_, String>(0)?).unwrap_or(Value::Null)))?;
    rows.collect()
}

pub fn recent_entry_x(kind: &str, limit: usize) -> Vec<Value> {
    with(|c| recent_entry_x_at(c, kind, limit)).unwrap_or_default()
}

pub fn insert_entry_features(f: &EntryFeatures) -> bool {
    with(|c| insert_entry_features_at(c, f)).unwrap_or(false)
}

pub fn grade_entry(id: &str, r: f64, now: i64) -> bool {
    with(|c| grade_entry_at(c, id, r, now)).unwrap_or(false)
}

pub fn grade_entry_px(id: &str, entry: f64, exit: f64, now: i64) -> bool {
    with(|c| grade_entry_px_at(c, id, entry, exit, now)).unwrap_or(false)
}

pub fn graded_entries() -> Vec<(String, Value, f64)> {
    with(graded_entries_at).unwrap_or_default()
}

// ───────────────────────────── LLM gateway cache ─────────────────────────────

/// A cached gateway answer, when it has not expired (`expires` 0 = kept forever).
pub fn llm_cache_get(key: &str) -> Option<String> {
    with(|c| c.query_row("SELECT report FROM llm_cache WHERE key = ?1 AND (expires = 0 OR expires >= ?2)", params![key, now()], |r| r.get::<_, String>(0)).optional()).flatten()
}

/// Save a gateway answer for `ttl_s` seconds (0 = forever).
pub fn llm_cache_put(key: &str, report: &str, ttl_s: i64) {
    let exp = if ttl_s <= 0 { 0 } else { now() + ttl_s };
    with(|c| {
        c.execute("INSERT OR REPLACE INTO llm_cache (key, ts, expires, report) VALUES (?1, ?2, ?3, ?4)", params![key, now(), exp, report])?;
        c.execute("DELETE FROM llm_cache WHERE expires > 0 AND expires < ?1", params![now()])
    });
}

// ───────────────────────────── research proposals and strategy blocks ─────────────────────────────

/// A parameter-change proposal from the overnight research. Nothing applies it: `approve` only
/// marks it and prints the change for you to make.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ResearchProposal {
    pub id: i64,
    pub ts: i64,
    pub strategy: String,
    /// "kill_rule", "parameter".
    pub kind: String,
    /// The config change, as text (e.g. `daytrade.setups: remove "orb"`).
    pub change: String,
    /// The code-computed numbers behind it, as JSON.
    pub stats: Value,
    /// Why (written by code, or drafted by the LLM from the stats).
    pub rationale: String,
    /// "pending", "approved", "rejected".
    pub status: String,
    pub decided: i64,
}

fn research_of(r: &rusqlite::Row) -> rusqlite::Result<ResearchProposal> {
    Ok(ResearchProposal {
        id: r.get(0)?,
        ts: r.get(1)?,
        strategy: r.get(2)?,
        kind: r.get(3)?,
        change: r.get(4)?,
        stats: serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or(Value::Null),
        rationale: r.get(6)?,
        status: r.get(7)?,
        decided: r.get(8)?,
    })
}

const RESEARCH_COLS: &str = "id, ts, strategy, kind, change, stats, rationale, status, decided";

/// Save a new pending proposal unless the same change for the strategy is already pending.
/// Returns its id (None when one was pending already).
pub fn insert_research_at(c: &Connection, p: &ResearchProposal) -> rusqlite::Result<Option<i64>> {
    let dup: Option<i64> = c
        .query_row("SELECT id FROM research_proposals WHERE strategy = ?1 AND change = ?2 AND status = 'pending'", params![p.strategy, p.change], |r| r.get(0))
        .optional()?;
    if dup.is_some() {
        return Ok(None);
    }
    c.execute(
        "INSERT INTO research_proposals (ts, strategy, kind, change, stats, rationale, status, decided) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', 0)",
        params![p.ts, p.strategy, p.kind, p.change, p.stats.to_string(), p.rationale],
    )?;
    Ok(Some(c.last_insert_rowid()))
}

/// Every proposal, newest first (`status` filters when given).
pub fn research_list_at(c: &Connection, status: Option<&str>) -> rusqlite::Result<Vec<ResearchProposal>> {
    let mut st = c.prepare(&format!("SELECT {RESEARCH_COLS} FROM research_proposals WHERE ?1 IS NULL OR status = ?1 ORDER BY id DESC"))?;
    let rows = st.query_map(params![status], research_of)?;
    rows.collect()
}

/// The latest `limit` research proposals (newest first), any status.
pub fn research_recent_at(c: &Connection, limit: usize) -> rusqlite::Result<Vec<ResearchProposal>> {
    let mut st = c.prepare(&format!("SELECT {RESEARCH_COLS} FROM research_proposals ORDER BY id DESC LIMIT ?1"))?;
    let rows = st.query_map(params![limit as i64], research_of)?;
    rows.collect()
}

/// Mark a pending proposal approved or rejected. Returns it after the change (None: no
/// pending proposal with that id).
pub fn research_decide_at(c: &Connection, id: i64, status: &str) -> rusqlite::Result<Option<ResearchProposal>> {
    let n = c.execute("UPDATE research_proposals SET status = ?2, decided = ?3 WHERE id = ?1 AND status = 'pending'", params![id, status, now()])?;
    if n == 0 {
        return Ok(None);
    }
    c.query_row(&format!("SELECT {RESEARCH_COLS} FROM research_proposals WHERE id = ?1"), params![id], research_of).optional()
}

/// Block new entries of a strategy (kept until [`unblock_strategy_at`]). The first reason stays.
pub fn block_strategy_at(c: &Connection, strategy: &str, reason: &str) -> rusqlite::Result<bool> {
    Ok(c.execute("INSERT OR IGNORE INTO strategy_blocks (strategy, ts, reason) VALUES (?1, ?2, ?3)", params![strategy, now(), reason])? == 1)
}

/// Lift a block and remember when (the kill rule then judges only trades after this). True
/// when it was blocked.
pub fn unblock_strategy_at(c: &Connection, strategy: &str) -> rusqlite::Result<bool> {
    let was = c.execute("DELETE FROM strategy_blocks WHERE strategy = ?1", params![strategy])? == 1;
    c.execute(
        "INSERT INTO strategy_enables (strategy, ts) VALUES (?1, ?2) ON CONFLICT(strategy) DO UPDATE SET ts = excluded.ts",
        params![strategy, now()],
    )?;
    Ok(was)
}

/// When each strategy was last re-enabled by hand (unix seconds).
pub fn strategy_enables_at(c: &Connection) -> rusqlite::Result<std::collections::HashMap<String, i64>> {
    let mut st = c.prepare("SELECT strategy, ts FROM strategy_enables")?;
    let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
    rows.collect()
}

pub fn strategy_enables() -> std::collections::HashMap<String, i64> {
    with(strategy_enables_at).unwrap_or_default()
}

/// Blocked strategies: (strategy, since, reason).
pub fn blocked_strategies_at(c: &Connection) -> rusqlite::Result<Vec<(String, i64, String)>> {
    let mut st = c.prepare("SELECT strategy, ts, reason FROM strategy_blocks ORDER BY strategy")?;
    let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    rows.collect()
}

pub fn insert_research(p: &ResearchProposal) -> Option<i64> {
    with(|c| insert_research_at(c, p)).flatten()
}

pub fn block_strategy(strategy: &str, reason: &str) -> bool {
    with(|c| block_strategy_at(c, strategy, reason)).unwrap_or(false)
}

/// Blocked strategies (empty when the history is unavailable).
pub fn blocked_strategies() -> Vec<(String, i64, String)> {
    with(blocked_strategies_at).unwrap_or_default()
}

/// Data of every event of `kind` since `since`, oldest first: (ts, symbol, data).
pub fn events_of_kind(kind: &str, since: i64) -> Vec<(i64, String, Value)> {
    with(|c| {
        let mut st = c.prepare("SELECT ts, symbol, data FROM events WHERE kind = ?1 AND ts >= ?2 ORDER BY id")?;
        let rows = st.query_map(params![kind, since], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or(Value::Null))))?;
        rows.collect()
    })
    .unwrap_or_default()
}

/// Row counts per table and per event kind, for `tvscan history`.
pub fn summary() -> Result<Vec<(String, i64)>> {
    let p = db_path().context("no home directory")?;
    let c = open_at(&p)?;
    let mut out = vec![];
    for t in ["events", "bars", "ai_calls", "proposals", "outcomes", "agent_weights", "research_proposals", "strategy_blocks", "strategy_enables"] {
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

    fn temp_db(tag: &str) -> (PathBuf, Connection) {
        let dir = std::env::temp_dir().join(format!("tvscan-store-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let c = open_at(&dir.join("t.db")).unwrap();
        (dir, c)
    }

    #[test]
    fn bars_load_by_range() {
        let (dir, c) = temp_db("bars_range");
        for t in [0, 300, 600, 900] {
            c.execute("INSERT INTO bars VALUES ('A','5m',?1,1,1,1,1,1)", params![t]).unwrap();
        }
        c.execute("INSERT INTO bars VALUES ('B','5m',250,1,1,1,1,1)", []).unwrap();
        // A live tick archived off the 5-minute grid is left out on read.
        c.execute("INSERT INTO bars VALUES ('A','5m',337,1,1,1,1,0)", []).unwrap();
        let got: Vec<i64> = load_bars_at(&c, "A", "5m", 150, 700).unwrap().iter().map(|b| b.t).collect();
        assert_eq!(got, vec![300, 600], "in range, on the grid");
        assert_eq!(load_bars_at(&c, "A", "5m", 0, i64::MAX).unwrap().len(), 4);
        assert!(load_bars_at(&c, "A", "1d", 0, i64::MAX).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn entry_features_are_graded_once_by_r() {
        let (dir, c) = temp_db("entry_features");
        let f = EntryFeatures {
            id: "e1".into(),
            ts: 10,
            engine: "daytrader".into(),
            kind: "daytrader:orb".into(),
            symbol: "AAPL".into(),
            long: false,
            entry: 100.0,
            risk: 2.0,
            score: 0.55,
            x: serde_json::json!([0.5, null]),
            raw: serde_json::json!({}),
        };
        assert!(insert_entry_features_at(&c, &f).unwrap());
        assert!(!insert_entry_features_at(&c, &f).unwrap(), "same id kept once");
        // A short from 100 out at 97 with 2 of risk: +1.5R.
        assert!(grade_entry_px_at(&c, "e1", 100.0, 97.0, 20).unwrap());
        assert!(!grade_entry_at(&c, "e1", -1.0, 21).unwrap(), "graded once");
        assert!(!grade_entry_px_at(&c, "missing", 1.0, 2.0, 20).unwrap());
        let g = graded_entries_at(&c).unwrap();
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].0, "daytrader:orb");
        assert!((g[0].2 - 1.5).abs() < 1e-9);
        assert_eq!(g[0].1, serde_json::json!([0.5, null]));
        assert_eq!(recent_entry_x_at(&c, "daytrader:orb", 5).unwrap(), vec![serde_json::json!([0.5, null])]);
        assert!(recent_entry_x_at(&c, "algo:x", 5).unwrap().is_empty());
        let o = outcomes_for_at(&c, "e1").unwrap();
        assert!(o[0].hit && o[0].horizon == TRADE_HORIZON);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn proposals_are_immutable_and_graded_once() {
        let (dir, c) = temp_db("proposals");
        let p = ProposalRow {
            id: "AAPL:2026-12-17:1".into(),
            ts: 100,
            symbol: "AAPL".into(),
            side: "LONG".into(),
            entry: 200.0,
            stop: 196.0,
            target: 208.0,
            horizon: "10d".into(),
            source: "pool".into(),
            votes: serde_json::json!([{ "role": "Quant", "score": 0.5 }]),
            status: "open".into(),
        };
        assert!(insert_proposal_at(&c, &p).unwrap());
        // A second insert under the same id keeps the first.
        assert!(!insert_proposal_at(&c, &ProposalRow { entry: 999.0, ..p.clone() }).unwrap());
        assert_eq!(proposal_at(&c, &p.id).unwrap().unwrap(), p);
        // Only the status can change.
        assert!(c.execute("UPDATE proposals SET entry = 1 WHERE id = ?1", params![p.id]).is_err());
        assert!(c.execute("DELETE FROM proposals", []).is_err());
        assert!(set_proposal_status_at(&c, &p.id, "graded").unwrap());
        assert_eq!(proposal_at(&c, &p.id).unwrap().unwrap().status, "graded");
        assert_eq!(proposals_since_at(&c, 50).unwrap().len(), 1);
        assert!(proposals_since_at(&c, 101).unwrap().is_empty());

        let o = OutcomeRow { proposal_id: p.id.clone(), horizon: "10d".into(), graded_ts: 200, r: 2.0, hit: true };
        assert!(insert_outcome_at(&c, &o).unwrap());
        assert!(!insert_outcome_at(&c, &OutcomeRow { r: -1.0, ..o.clone() }).unwrap());
        assert_eq!(outcomes_for_at(&c, &p.id).unwrap(), vec![o]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn research_proposals_need_a_decision_and_blocks_persist() {
        let (_p, c) = temp_db("research");
        let p = ResearchProposal { id: 0, ts: 1, strategy: "orb".into(), kind: "kill_rule".into(), change: "remove orb".into(), stats: serde_json::json!({"n": 50}), rationale: "r".into(), status: String::new(), decided: 0 };
        let id = insert_research_at(&c, &p).unwrap().unwrap();
        assert_eq!(insert_research_at(&c, &p).unwrap(), None, "the same pending change is not saved twice");
        assert_eq!(research_list_at(&c, Some("pending")).unwrap().len(), 1);
        let d = research_decide_at(&c, id, "approved").unwrap().unwrap();
        assert_eq!(d.status, "approved");
        assert!(research_decide_at(&c, id, "rejected").unwrap().is_none(), "decided once");
        assert!(c.execute("DELETE FROM research_proposals", []).is_err());
        assert!(block_strategy_at(&c, "orb", "kill rule").unwrap());
        assert!(!block_strategy_at(&c, "orb", "again").unwrap());
        assert_eq!(blocked_strategies_at(&c).unwrap()[0].2, "kill rule");
        assert!(unblock_strategy_at(&c, "orb").unwrap());
        assert!(blocked_strategies_at(&c).unwrap().is_empty());
        assert!(strategy_enables_at(&c).unwrap()["orb"] > 0, "the enable time is kept");
        for k in 0..5 {
            insert_research_at(&c, &ResearchProposal { change: format!("change {k}"), ..p.clone() }).unwrap();
        }
        let recent = research_recent_at(&c, 3).unwrap();
        assert_eq!(recent.len(), 3, "capped");
        assert_eq!(recent[0].change, "change 4", "newest first");
    }

    #[test]
    fn agent_weights_upsert_by_role_and_context() {
        let (dir, c) = temp_db("weights");
        let w = AgentWeight { role: "Quant".into(), context: "midday|chop".into(), w: 1.0, n: 1, updated: 1 };
        set_weight_at(&c, &w).unwrap();
        set_weight_at(&c, &AgentWeight { w: 1.4, n: 2, updated: 2, ..w.clone() }).unwrap();
        set_weight_at(&c, &AgentWeight { context: "all".into(), ..w.clone() }).unwrap();
        let ws = weights_at(&c).unwrap();
        assert_eq!(ws.len(), 2);
        let mid = ws.iter().find(|x| x.context == "midday|chop").unwrap();
        assert_eq!((mid.w, mid.n, mid.updated), (1.4, 2, 2));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn one_bad_row_never_loses_the_batch() {
        let (dir, c) = temp_db("robust");
        c.execute_batch("CREATE TRIGGER no_bad BEFORE INSERT ON events WHEN NEW.kind = 'Bad' BEGIN SELECT RAISE(ABORT, 'bad row'); END;").unwrap();
        let row = |k: &str| EventRow { ts: 1, kind: k.into(), market: "us".into(), symbol: "X".into(), data: "{}".into() };
        let rows = vec![row("Good"), row("Bad"), row("Good")];
        assert_eq!(insert_events_robust(&c, &rows), 2);
        let n: i64 = c.query_row("SELECT COUNT(*) FROM events WHERE kind = 'Good'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2);
        assert_eq!(insert_events_robust(&c, &[row("Good")]), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_writer_batches_rows_into_events() {
        let (dir, c) = temp_db("writer");
        let path = dir.join("t.db");
        drop(c);
        let batches = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let b2 = batches.clone();
        let (tx, h) = spawn_writer(move |rows| {
            let c = open_at(&path).unwrap();
            insert_events(&c, rows).unwrap();
            b2.lock().unwrap().push(rows.len());
        });
        for i in 0..1000 {
            tx.send(EventRow { ts: i, kind: "Test".into(), market: "us".into(), symbol: "X".into(), data: "{}".into() }).unwrap();
        }
        // Closing the channel and joining (what shutdown_writer does) writes everything queued.
        drop(tx);
        h.join().unwrap();
        let c = open_at(&dir.join("t.db")).unwrap();
        let n: i64 = c.query_row("SELECT COUNT(*) FROM events WHERE kind = 'Test'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1000);
        let b = batches.lock().unwrap();
        assert_eq!(b.iter().sum::<usize>(), 1000);
        assert!(b.iter().all(|n| *n <= BATCH));
        let _ = std::fs::remove_dir_all(dir);
    }
}
