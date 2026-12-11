//! Multi-agent pool.
//!
//! Six agents share a pool of worker slots (`[pool] workers`, at least 5), so network-heavy
//! jobs run in parallel without flooding the data sources:
//!
//! | Agent         | Job |
//! |---------------|-----|
//! | Scout         | Picks candidates: your TradingView chart, your watchlist, today's movers, the breakout scan. |
//! | Technician    | Rule-based read: breakout/breakdown, trend, RSI, MACD, ADX/CHOP, Bollinger, Parabolic SAR, candlestick patterns. Votes −1..+1. |
//! | Quant         | Machine-learning read: random-forest probability that a 2:1 long or short works from here. Votes −1..+1. |
//! | News Analyst  | Catalysts and investor mood (headline tone, analyst consensus, the move). Votes −1..+1. |
//! | Risk Manager  | Combines the votes with learned weights, applies vetoes (earnings, liquidity, volatility, open-risk cap) and sizes the position. |
//! | Learner       | Grades every past call once its outcome is known, re-weights the voting agents (Hedge / multiplicative weights), and retrains the Quant's model on a schedule. |
//!
//! Optionally a Claude **Strategist** writes a thesis for each approved proposal, reading the
//! votes and model probabilities. Proposals are suggestions only: nothing here places orders.

use crate::bars::{self, Bar, Timeframe};
use crate::config::Config;
use crate::ml::{self, Model, HORIZON, STOP_ATR, TARGET_ATR};
use crate::research::{self, Research};
use crate::scanner::{bare, Scanner};
use crate::signals::Action;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::Semaphore;

// ───────────────────────────── config ─────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PoolCfg {
    /// Run the pool automatically in the desktop app.
    pub enabled: bool,
    /// Concurrent worker slots shared by all agents (minimum 5).
    pub workers: usize,
    /// Minutes between agent cycles.
    pub interval_min: u64,
    /// Most candidates the Scout hands over per cycle.
    pub max_candidates: usize,
    /// Combined confidence (0..1) needed for a proposal.
    pub threshold: f64,
    /// For position sizing.
    pub account_size: f64,
    /// Risk per trade, % of account (the stop is 1 ATR away).
    pub risk_pct: f64,
    /// Largest position, % of account.
    pub max_position_pct: f64,
    /// Most open proposals at once.
    pub max_open: usize,
    /// Ask Claude to write a thesis for each proposal (uses API credits).
    pub use_claude: bool,
    /// Retrain the ML model when it is older than this.
    pub retrain_days: f64,
    /// Liquid S&P 500 / NASDAQ-100 names used for training.
    pub train_symbols: usize,
    /// Always evaluated by the Scout.
    pub watchlist: Vec<String>,
}

impl Default for PoolCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            workers: 6,
            interval_min: 15,
            max_candidates: 12,
            threshold: 0.30,
            account_size: 25_000.0,
            risk_pct: 0.5,
            max_position_pct: 20.0,
            max_open: 5,
            use_claude: false,
            retrain_days: 7.0,
            train_symbols: 150,
            watchlist: vec![],
        }
    }
}

// ───────────────────────────── agents ─────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Role {
    Scout,
    Technician,
    Quant,
    NewsAnalyst,
    RiskManager,
    Learner,
}

impl Role {
    pub const ALL: [Role; 6] = [Role::Scout, Role::Technician, Role::Quant, Role::NewsAnalyst, Role::RiskManager, Role::Learner];
    pub const VOTERS: [Role; 3] = [Role::Technician, Role::Quant, Role::NewsAnalyst];
    pub fn label(&self) -> &'static str {
        match self {
            Role::Scout => "Scout",
            Role::Technician => "Technician",
            Role::Quant => "Quant (ML)",
            Role::NewsAnalyst => "News Analyst",
            Role::RiskManager => "Risk Manager",
            Role::Learner => "Learner",
        }
    }
    pub fn job(&self) -> &'static str {
        match self {
            Role::Scout => "Finds candidates: chart, watchlist, today's movers, breakout scan",
            Role::Technician => "Indicators, breakouts, Parabolic SAR, candlestick patterns",
            Role::Quant => "Random-forest odds that a 2:1 trade works",
            Role::NewsAnalyst => "Catalysts, headline tone, analysts, investor mood",
            Role::RiskManager => "Weighs votes, vetoes bad trades, sizes positions",
            Role::Learner => "Grades past calls, re-weights agents, retrains the model",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentState {
    pub role: Role,
    pub busy: bool,
    pub status: String,
    pub jobs: u64,
    pub errors: u64,
    pub last_run: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Vote {
    pub role: Role,
    /// −1 (strong short) .. +1 (strong long)
    pub score: f64,
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Outcome {
    pub resolved_at: i64,
    /// R for a long and a short from the evaluation price (1 ATR stop, 2 ATR target, 10 bars).
    pub r_long: f64,
    pub r_short: f64,
    pub result: String,
}

/// One evaluation of one stock (one per symbol per day). `proposed` = the pool suggested a trade.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub created: i64,
    pub symbol: String,
    pub ticker: String,
    pub side: String,
    pub close: f64,
    pub atr: f64,
    pub entry: f64,
    pub stop: f64,
    pub target: f64,
    pub shares: u64,
    pub risk_usd: f64,
    pub confidence: f64,
    pub votes: Vec<Vote>,
    pub proposed: bool,
    pub vetoes: Vec<String>,
    pub why: Vec<String>,
    pub p_long: Option<f64>,
    pub p_short: Option<f64>,
    pub thesis: Option<String>,
    pub claude_verdict: Option<String>,
    pub outcome: Option<Outcome>,
    #[serde(default)]
    pub learned: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RoleStats {
    pub calls: u64,
    pub correct: u64,
    pub sum_r: f64,
}

/// How good the pool was at one point in time: written after every learning round and
/// retrain, so the app can chart whether the agents are getting better at picking stocks.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SkillPoint {
    pub ts: i64,
    /// Every graded evaluation so far.
    pub graded: usize,
    /// Graded proposals (the trades the pool actually suggested).
    pub proposals: usize,
    /// Share of graded proposals that made money (0..1).
    pub hit_rate: f64,
    /// Average R per graded proposal.
    pub avg_r: f64,
    /// Hit rate of the last 20 graded proposals (recent form).
    pub recent_hit_rate: f64,
    pub weights: BTreeMap<Role, f64>,
    /// Per voter: share of its directional votes that were right.
    pub accuracy: BTreeMap<Role, f64>,
    pub auc_long: f64,
    pub auc_short: f64,
    pub event: String,
}

/// Everything the pool remembers between runs (~/.config/tvscan/journal.json).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Journal {
    pub entries: Vec<Entry>,
    pub weights: BTreeMap<Role, f64>,
    pub stats: BTreeMap<Role, RoleStats>,
    #[serde(default)]
    pub skill: Vec<SkillPoint>,
}

impl Default for Journal {
    fn default() -> Self {
        Self { entries: vec![], weights: Role::VOTERS.iter().map(|r| (*r, 1.0)).collect(), stats: BTreeMap::new(), skill: vec![] }
    }
}

impl Journal {
    pub fn path() -> Option<PathBuf> {
        Config::data_dir().map(|d| d.join("journal.json"))
    }
    pub fn load() -> Journal {
        Self::path().and_then(|p| std::fs::read(p).ok()).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }
    pub fn save(&self) -> Result<()> {
        let p = Self::path().context("no home directory")?;
        std::fs::create_dir_all(p.parent().unwrap())?;
        let tmp = p.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(tmp, p)?;
        Ok(())
    }
    pub fn weight(&self, r: Role) -> f64 {
        self.weights.get(&r).copied().unwrap_or(1.0)
    }

    /// Snapshot of the pool's track record right now.
    pub fn snapshot(&self, auc: (f64, f64), event: &str) -> SkillPoint {
        let graded: Vec<&Entry> = self.entries.iter().filter(|e| e.outcome.is_some()).collect();
        let mut props: Vec<&Entry> = graded.iter().copied().filter(|e| e.proposed).collect();
        props.sort_by_key(|e| e.created);
        let r_of = |e: &Entry| {
            let o = e.outcome.as_ref().unwrap();
            if e.side == "LONG" { o.r_long } else { o.r_short }
        };
        let hits = props.iter().filter(|e| r_of(e) > 0.0).count();
        let recent: Vec<&&Entry> = props.iter().rev().take(20).collect();
        let recent_hits = recent.iter().filter(|e| r_of(e) > 0.0).count();
        SkillPoint {
            ts: now(),
            graded: graded.len(),
            proposals: props.len(),
            hit_rate: if props.is_empty() { 0.0 } else { hits as f64 / props.len() as f64 },
            avg_r: if props.is_empty() { 0.0 } else { props.iter().map(|e| r_of(e)).sum::<f64>() / props.len() as f64 },
            recent_hit_rate: if recent.is_empty() { 0.0 } else { recent_hits as f64 / recent.len() as f64 },
            weights: self.weights.clone(),
            accuracy: self.stats.iter().filter(|(_, s)| s.calls > 0).map(|(r, s)| (*r, s.correct as f64 / s.calls as f64)).collect(),
            auc_long: auc.0,
            auc_short: auc.1,
            event: event.to_string(),
        }
    }
}

/// One thing an agent did, for the live activity feed.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Activity {
    pub ts: i64,
    pub role: Role,
    /// "fetch", "read", "vote", "decide", "learn" or "error".
    pub kind: &'static str,
    pub text: String,
}

/// Running totals of the records the agents fetched since the app started.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Fetched {
    pub scans: u64,
    pub scan_rows: u64,
    pub charts: u64,
    pub bars: u64,
    pub news: u64,
    pub graded: u64,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct PoolState {
    pub agents: Vec<AgentState>,
    pub workers: usize,
    pub workers_busy: usize,
    pub cycle_running: bool,
    pub last_cycle: i64,
    pub training: Option<String>,
    pub log: Vec<String>,
    /// Newest first, at most 500.
    pub activity: std::collections::VecDeque<Activity>,
    pub fetched: Fetched,
    /// What each agent is working on right now (symbol or step).
    pub current: BTreeMap<Role, String>,
}

// ───────────────────────────── the pool ─────────────────────────────

#[derive(Clone)]
pub struct Pool {
    pub sc: Scanner,
    pub state: Arc<Mutex<PoolState>>,
    pub journal: Arc<Mutex<Journal>>,
    pub model: Arc<RwLock<Option<Model>>>,
    /// SPY regime for the Quant's market features: (fetched at, market).
    market: Arc<RwLock<Option<(i64, Arc<ml::Market>)>>>,
    workers: Arc<Semaphore>,
    busy: Arc<std::sync::atomic::AtomicUsize>,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

pub fn ny_day(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|d| d.with_timezone(&chrono_tz::America::New_York).format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

impl Pool {
    pub fn new(sc: Scanner, cfg: &PoolCfg) -> Self {
        let workers = cfg.workers.max(5);
        let state = PoolState {
            agents: Role::ALL.iter().map(|r| AgentState { role: *r, busy: false, status: "idle".into(), jobs: 0, errors: 0, last_run: 0 }).collect(),
            workers,
            ..Default::default()
        };
        Self {
            sc,
            state: Arc::new(Mutex::new(state)),
            journal: Arc::new(Mutex::new(Journal::load())),
            model: Arc::new(RwLock::new(Model::load())),
            market: Arc::new(RwLock::new(None)),
            workers: Arc::new(Semaphore::new(workers)),
            busy: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    fn st(&self) -> std::sync::MutexGuard<'_, PoolState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn jr(&self) -> std::sync::MutexGuard<'_, Journal> {
        self.journal.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn log(&self, msg: impl Into<String>) {
        let msg = msg.into();
        crate::store::record("pool_log", "", "", &serde_json::json!({ "msg": msg }));
        let line = format!("{} {}", chrono::Local::now().format("%H:%M:%S"), msg);
        let mut s = self.st();
        s.log.insert(0, line);
        s.log.truncate(300);
    }

    /// Record one agent action in the activity feed.
    pub fn act(&self, role: Role, kind: &'static str, text: impl Into<String>) {
        let text = text.into();
        crate::store::record("pool_activity", "", "", &serde_json::json!({ "role": format!("{role:?}"), "kind": kind, "text": text }));
        let mut s = self.st();
        s.activity.push_front(Activity { ts: now(), role, kind, text });
        s.activity.truncate(500);
    }

    fn count(&self, f: impl FnOnce(&mut Fetched)) {
        f(&mut self.st().fetched);
    }

    fn set(&self, role: Role, busy: bool, status: impl Into<String>) {
        let mut s = self.st();
        if let Some(a) = s.agents.iter_mut().find(|a| a.role == role) {
            a.busy = busy;
            a.status = status.into();
            let st = a.status.clone();
            if busy {
                s.current.insert(role, st);
            } else {
                s.current.remove(&role);
            }
            let Some(a) = s.agents.iter_mut().find(|a| a.role == role) else { return };
            if !busy {
                a.jobs += 1;
                a.last_run = now();
            }
        }
    }
    fn fail(&self, role: Role, e: impl std::fmt::Display) {
        {
            let mut s = self.st();
            if let Some(a) = s.agents.iter_mut().find(|a| a.role == role) {
                a.errors += 1;
                a.busy = false;
                a.status = format!("error: {e}");
            }
        }
        self.log(format!("{}: {e}", role.label()));
        self.act(role, "error", e.to_string());
    }

    /// Run `f` on a worker slot.
    async fn on_worker<T>(&self, f: impl std::future::Future<Output = T>) -> T {
        let _permit = self.workers.acquire().await;
        let b = self.busy.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        self.st().workers_busy = b;
        let r = f.await;
        let b = self.busy.fetch_sub(1, std::sync::atomic::Ordering::Relaxed) - 1;
        self.st().workers_busy = b;
        r
    }

    // ───────── Scout ─────────

    async fn scout(&self, cfg: &Config, chart: Option<String>) -> Vec<(String, String)> {
        self.set(Role::Scout, true, "scanning for candidates");
        let mut out: Vec<(String, String)> = vec![];
        let mut seen = HashSet::new();
        let mut push = |sym: String, why: &str, out: &mut Vec<(String, String)>| {
            let b = bare(&sym);
            if !b.is_empty() && seen.insert(b) {
                out.push((sym, why.to_string()));
            }
        };
        if let Some(c) = chart.filter(|c| crate::market::Market::of(c) == crate::market::Market::Us) {
            push(c, "on your TradingView chart", &mut out);
        }
        // The pool's model and news agents are built on US stocks: ASX stocks are left to the
        // Quant Lab (which knows ASX session times) rather than mixed up with US namesakes.
        for w in cfg.my_stocks().iter().filter(|w| crate::market::Market::of(w) == crate::market::Market::Us) {
            push(w.clone(), "in My stocks", &mut out);
        }
        let opt = crate::movers::Options { universe: cfg.daily.universe.clone(), max_results: 8, news_hours: 18, always: vec![] };
        self.act(Role::Scout, "fetch", format!("Scanning today's movers in {} with TradingView quotes and {} news feeds", cfg.daily.universe.join(" + "), cfg.news_sources.len()));
        match self.on_worker(crate::movers::scan(&self.sc, &cfg.news_sources, &opt)).await {
            Ok(rep) => {
                self.count(|f| {
                    f.scans += 1;
                    f.scan_rows += rep.movers.len() as u64;
                });
                self.act(Role::Scout, "read", format!("Movers: {}", rep.movers.iter().take(6).map(|m| format!("{} ({})", m.row.symbol, m.primary.label())).collect::<Vec<_>>().join(", ")));
                for m in rep.movers.iter().take(6) {
                    push(m.row.ticker.clone(), &format!("today's mover ({})", m.primary.label()), &mut out);
                }
            }
            Err(e) => self.log(format!("Scout: movers scan failed: {e:#}")),
        }
        if let Ok((_, p)) = cfg.profile(Some("breakout")) {
            self.act(Role::Scout, "fetch", "Running the TradingView breakout scan");
            if let Ok((matched, rows)) = self.on_worker(self.sc.scan(&p)).await {
                self.count(|f| {
                    f.scans += 1;
                    f.scan_rows += rows.len() as u64;
                });
                self.act(Role::Scout, "read", format!("Breakout scan: {matched} matches, top {}", rows.iter().take(6).map(|r| r.symbol.clone()).collect::<Vec<_>>().join(", ")));
                for r in rows.iter().take(6) {
                    push(r.ticker.clone(), "breakout scan", &mut out);
                }
            }
        }
        out.truncate(cfg.pool.max_candidates.max(1));
        self.act(Role::Scout, "decide", format!("Handed over {} candidates: {}", out.len(), out.iter().map(|(s, w)| format!("{} ({w})", bare(s))).collect::<Vec<_>>().join(", ")));
        self.set(Role::Scout, false, format!("{} candidates", out.len()));
        out
    }

    // ───────── voters ─────────

    fn technician(&self, r: &Research) -> Vote {
        let s = &r.signal;
        let x = (s.score - 50.0) / 50.0; // −1..1
        let (score, why) = match s.action {
            Action::BuyBreakout => ((0.55 + 0.45 * x.max(0.0)).min(1.0), "breakout confirmed"),
            Action::Watch => (0.25 + 0.2 * x.max(0.0), "pressing resistance"),
            Action::SellBreakdown => (-(0.55 + 0.45 * (-x).max(0.0)).min(1.0), "breakdown confirmed"),
            Action::Avoid => (0.0, "conditions to avoid"),
            Action::Neutral => (0.35 * x, "no setup"),
        };
        let mut note = format!("{} · score {:.0}", why, s.score);
        if !s.ind.patterns.is_empty() {
            note.push_str(&format!(" · {}", s.ind.patterns.join(", ")));
        }
        note.push_str(&format!(" · SAR {}", if s.ind.psar_long { "long" } else { "short" }));
        Vote { role: Role::Technician, score: score.clamp(-1.0, 1.0), note }
    }

    /// Refresh the SPY market regime at most once an hour.
    async fn refresh_market(&self) {
        let fresh = self.market.read().map(|m| m.as_ref().map(|(t, _)| now() - t < 3600).unwrap_or(false)).unwrap_or(false);
        if fresh {
            return;
        }
        match self.on_worker(bars::fetch_range(self.sc.http(), ml::MARKET, "1d", "2y")).await {
            Ok(b) => *self.market.write().unwrap_or_else(|e| e.into_inner()) = Some((now(), Arc::new(ml::Market::new(&b)))),
            Err(e) => self.fail(Role::Quant, format!("SPY download failed: {e:#}")),
        }
    }

    fn quant(&self, bars: &[Bar]) -> (Vote, Option<(f64, f64)>) {
        let m = self.model.read().unwrap_or_else(|e| e.into_inner());
        let Some(m) = m.as_ref() else {
            return (Vote { role: Role::Quant, score: 0.0, note: "no model trained yet".into() }, None);
        };
        let Some(mkt) = self.market.read().ok().and_then(|g| g.as_ref().map(|(_, m)| m.clone())) else {
            return (Vote { role: Role::Quant, score: 0.0, note: "no SPY data for market features".into() }, None);
        };
        let Some((pl, ps)) = m.predict_last(bars, &mkt) else {
            return (Vote { role: Role::Quant, score: 0.0, note: "not enough history".into() }, None);
        };
        // Edge over the base rate, scaled by how well the model ranked out-of-sample.
        let (bl, bs) = (m.report.long.base_rate, m.report.short.base_rate);
        // Skill from AUC averaged over every walk-forward test year, not just the latest.
        let (auc_l, auc_s) = m.report.mean_auc();
        let skill_l = ((auc_l - 0.5) * 10.0).clamp(0.0, 1.0);
        let skill_s = ((auc_s - 0.5) * 10.0).clamp(0.0, 1.0);
        let score = ((pl - bl) / bl.max(0.05) * skill_l - (ps - bs) / bs.max(0.05) * skill_s).clamp(-1.0, 1.0);
        let note = format!("P(long 2:1) {:.0}% vs {:.0}% base · P(short 2:1) {:.0}% vs {:.0}% base", pl * 100.0, bl * 100.0, ps * 100.0, bs * 100.0);
        (Vote { role: Role::Quant, score, note }, Some((pl, ps)))
    }

    fn news(&self, r: &Research) -> Vote {
        let m = &r.mood;
        let mut score = (m.score / 100.0) * 0.9;
        let mut note = format!("{} ({:+.0}) · {}", m.label, m.score, m.headlines);
        note.push_str(" headlines");
        let fresh: Vec<&crate::news::NewsItem> = r.news.iter().filter(|n| n.age_min() <= 24 * 60).collect();
        let cats: Vec<crate::sentiment::Catalyst> = fresh.iter().map(|n| crate::sentiment::classify(&n.title)).collect();
        if let Some(c) = crate::sentiment::dominant(&cats) {
            note.push_str(&format!(" · catalyst: {}", c.label()));
            score *= 0.7 + 0.5 * c.weight();
        }
        if fresh.is_empty() {
            score *= 0.5;
        }
        Vote { role: Role::NewsAnalyst, score: score.clamp(-1.0, 1.0), note }
    }

    // ───────── one cycle ─────────

    /// Scout → (Technician, Quant, News Analyst) → Risk Manager → (Strategist). Returns today's proposals.
    pub async fn cycle(&self, cfg: &Config, chart: Option<String>) -> Vec<Entry> {
        {
            let mut s = self.st();
            if s.cycle_running {
                return vec![];
            }
            s.cycle_running = true;
        }
        self.log("cycle started");
        let (cands, _) = tokio::join!(self.scout(cfg, chart), self.refresh_market());
        let mut set = tokio::task::JoinSet::new();
        for (sym, why) in cands {
            let (me, cfg) = (self.clone(), cfg.clone());
            set.spawn(async move {
                me.set(Role::Technician, true, format!("reading {}", bare(&sym)));
                me.act(Role::Technician, "fetch", format!("{}: downloading 1 year of daily bars (Yahoo), TradingView quote and headlines", bare(&sym)));
                let r = me.on_worker(research::run(&me.sc, &cfg.news_sources, &sym, Timeframe::Daily)).await;
                if let Ok(r) = &r {
                    me.count(|f| {
                        f.charts += 1;
                        f.bars += r.bars.len() as u64;
                        f.news += r.news.len() as u64;
                    });
                }
                (sym, why, r)
            });
        }
        let mut evaluated: Vec<Entry> = vec![];
        while let Some(Ok((sym, why, r))) = set.join_next().await {
            match r {
                Ok(r) => evaluated.push(self.evaluate(cfg, &r, &why)),
                Err(e) => self.fail(Role::Technician, format!("{}: {e:#}", bare(&sym))),
            }
        }
        self.set(Role::Technician, false, format!("{} charts read", evaluated.len()));
        self.set(Role::Quant, false, if self.model.read().map(|m| m.is_some()).unwrap_or(false) { "scored candidates" } else { "waiting for first training" });
        self.set(Role::NewsAnalyst, false, "scored candidates");

        // Risk Manager: open-risk cap across today's proposals, strongest first.
        evaluated.sort_by(|a, b| b.confidence.abs().partial_cmp(&a.confidence.abs()).unwrap());
        let open_now = self.jr().entries.iter().filter(|e| e.proposed && e.outcome.is_none() && ny_day(e.created) != ny_day(now())).count();
        let mut slots = cfg.pool.max_open.saturating_sub(open_now);
        for e in evaluated.iter_mut() {
            if e.proposed {
                if slots == 0 {
                    e.proposed = false;
                    e.vetoes.push(format!("open-proposal cap ({}) reached", cfg.pool.max_open));
                } else {
                    slots -= 1;
                }
            }
        }
        let approved = evaluated.iter().filter(|e| e.proposed).count();
        self.set(Role::RiskManager, false, format!("{approved} approved of {}", evaluated.len()));

        // Strategist (Claude): explain the approved ones.
        if cfg.pool.use_claude {
            for e in evaluated.iter_mut().filter(|e| e.proposed) {
                let opts = crate::ai::AiOptions::background_from_cfg(&cfg.ai);
                let ctx = serde_json::json!({ "proposal": &e, "note": "Votes are from a rule-based technician, a random-forest model (probabilities vs base rates) and a news/sentiment analyst, weighted by each agent's track record." });
                let q = format!("Our agent pool proposes a {} trade in {}. Interpret the votes and model outputs, check for anything the agents missed, and say whether you agree.", e.side, e.symbol);
                match self.on_worker(crate::ai::analyze(self.sc.http(), &opts, None, &ctx, &q)).await {
                    Ok(rep) => {
                        e.claude_verdict = Some(rep.verdict.clone());
                        e.thesis = Some(rep.text);
                    }
                    Err(err) => self.log(format!("Strategist: {err:#}")),
                }
            }
        }

        // Journal: one entry per symbol per day (latest evaluation wins while unresolved).
        {
            let mut j = self.jr();
            for e in &evaluated {
                if let Some(old) = j.entries.iter_mut().find(|x| x.id == e.id && x.outcome.is_none()) {
                    let keep_proposed = old.proposed;
                    *old = e.clone();
                    // Once proposed today, keep it proposed so it gets graded.
                    old.proposed |= keep_proposed;
                } else if !j.entries.iter().any(|x| x.id == e.id) {
                    j.entries.push(e.clone());
                }
            }
            let _ = j.save();
        }
        for e in evaluated.iter().filter(|e| e.proposed) {
            self.log(format!("PROPOSAL {} {} conf {:.2}: {} sh, entry {:.2} stop {:.2} target {:.2}", e.side, e.symbol, e.confidence, e.shares, e.entry, e.stop, e.target));
        }
        {
            let mut s = self.st();
            s.cycle_running = false;
            s.last_cycle = now();
        }
        self.log(format!("cycle done: {} evaluated, {approved} proposed", evaluated.len()));
        evaluated
    }

    fn evaluate(&self, cfg: &Config, r: &Research, why: &str) -> Entry {
        let tech = self.technician(r);
        let (quant, probs) = self.quant(&r.bars);
        let news = self.news(r);
        let sym = bare(&r.ticker);
        self.act(Role::Technician, "vote", format!("{sym} {:+.2}: {} ({} bars)", tech.score, tech.note, r.bars.len()));
        self.act(Role::Quant, "vote", format!("{sym} {:+.2}: {}", quant.score, quant.note));
        self.act(Role::NewsAnalyst, "vote", format!("{sym} {:+.2}: {} ({} headlines read)", news.score, news.note, r.news.len()));
        let votes = vec![tech, quant, news];
        let (wsum, num) = {
            let j = self.jr();
            votes.iter().fold((0.0, 0.0), |(w, n), v| {
                let wt = j.weight(v.role);
                (w + wt, n + wt * v.score)
            })
        };
        let conf = if wsum > 0.0 { num / wsum } else { 0.0 };
        let long = conf >= 0.0;
        let s = &r.signal;
        let close = s.ind.close;
        let atr = s.ind.atr;
        let mut vetoes = vec![];
        if conf.abs() < cfg.pool.threshold {
            vetoes.push(format!("confidence {:.2} below {:.2}", conf.abs(), cfg.pool.threshold));
        }
        if s.action == Action::Avoid {
            let keys = ["Choppy", "Extended", "overbought", "Earnings", "Thin volume"];
            let why = s.warnings.iter().find(|w| keys.iter().any(|k| w.contains(k))).or(s.warnings.first()).cloned().unwrap_or_default();
            vetoes.push(format!("Technician says avoid: {why}"));
        }
        if long && s.action == Action::SellBreakdown || !long && s.action == Action::BuyBreakout {
            vetoes.push("votes disagree with the chart signal".into());
        }
        if s.warnings.iter().any(|w| w.starts_with("Earnings in")) {
            vetoes.push("earnings within 3 days".into());
        }
        if !(atr > 0.0) || atr / close > 0.08 {
            vetoes.push(format!("too volatile: ATR {:.1}% of price", atr / close * 100.0));
        }
        if !long {
            // Data-driven: block shorts while every short strategy lost money out-of-sample.
            let m = self.model.read().unwrap_or_else(|e| e.into_inner());
            if let Some(m) = m.as_ref() {
                let best = m.report.backtest.iter().filter(|b| b.side == "short" && b.trades >= 30).map(|b| b.avg_r).fold(f64::MIN, f64::max);
                if best <= 0.0 {
                    vetoes.push(format!("shorts lost money in the out-of-sample backtest (best {:+.2}R/trade)", best.max(-9.99)));
                }
            }
        }
        if s.ind.avg_volume < 500_000.0 {
            vetoes.push("thin volume".into());
        }
        let votes_agree = votes.iter().filter(|v| v.score.abs() >= 0.15).all(|v| (v.score >= 0.0) == long);
        if !votes_agree {
            vetoes.push("agents disagree on direction".into());
        }
        let (entry, stop, target) = if long {
            (close, close - STOP_ATR * atr, close + TARGET_ATR * atr)
        } else {
            (close, close + STOP_ATR * atr, close - TARGET_ATR * atr)
        };
        let risk_usd = cfg.pool.account_size * cfg.pool.risk_pct / 100.0;
        let per_share = (entry - stop).abs().max(0.01);
        let cap = cfg.pool.account_size * cfg.pool.max_position_pct / 100.0 / entry.max(0.01);
        let shares = (risk_usd / per_share).min(cap).floor().max(0.0) as u64;
        if shares == 0 {
            vetoes.push("position size rounds to 0 shares".into());
        }
        let r2 = |x: f64| (x * 100.0).round() / 100.0;
        if vetoes.is_empty() {
            self.act(Role::RiskManager, "decide", format!("{sym}: PROPOSE {} · confidence {:.2} · {} shares, entry {:.2} stop {:.2} target {:.2}", if long { "LONG" } else { "SHORT" }, conf, shares, entry, stop, target));
        } else {
            self.act(Role::RiskManager, "decide", format!("{sym}: pass (confidence {:.2}) · {}", conf, vetoes.join("; ")));
        }
        let created = now();
        let symbol = bare(&r.ticker);
        Entry {
            id: format!("{}:{}", symbol, ny_day(created)),
            created,
            symbol,
            ticker: r.ticker.clone(),
            side: if long { "LONG".into() } else { "SHORT".into() },
            close,
            atr,
            entry: r2(entry),
            stop: r2(stop),
            target: r2(target),
            shares,
            risk_usd: r2(shares as f64 * per_share),
            confidence: r2(conf),
            votes,
            proposed: vetoes.is_empty(),
            vetoes,
            why: vec![why.to_string()],
            p_long: probs.map(|p| p.0),
            p_short: probs.map(|p| p.1),
            thesis: None,
            claude_verdict: None,
            outcome: None,
            learned: false,
        }
    }

    // ───────── Learner ─────────

    /// Grade past evaluations whose 10-bar window is over, update agent weights (Hedge).
    pub async fn learn(&self) -> Result<usize> {
        self.set(Role::Learner, true, "grading past calls");
        let pending: Vec<Entry> = self.jr().entries.iter().filter(|e| e.outcome.is_none() && now() - e.created > 86_400).cloned().collect();
        let mut graded = 0;
        for e in pending {
            let bars = match self.on_worker(bars::fetch_range(self.sc.http(), &e.ticker, "1d", "6mo")).await {
                Ok(b) => b,
                Err(err) => {
                    self.log(format!("Learner: {}: {err:#}", e.symbol));
                    continue;
                }
            };
            if let Some(o) = grade(&e, &bars) {
                self.act(
                    Role::Learner,
                    "learn",
                    format!("Graded {} from {}: {} · long {:+.1}R / short {:+.1}R{}", e.symbol, ny_day(e.created), o.result, o.r_long, o.r_short, if e.proposed { format!(" · our {} call {}", e.side, if (if e.side == "LONG" { o.r_long } else { o.r_short }) > 0.0 { "was RIGHT" } else { "was wrong" }) } else { String::new() }),
                );
                self.count(|f| f.graded += 1);
                let mut j = self.jr();
                if let Some(x) = j.entries.iter_mut().find(|x| x.id == e.id) {
                    x.outcome = Some(o);
                    graded += 1;
                }
            }
        }
        // Multiplicative-weights update for each voter, once per graded entry.
        let eta = 0.15;
        let before: BTreeMap<Role, f64> = self.jr().weights.clone();
        let auc = self.model.read().ok().and_then(|m| m.as_ref().map(|m| m.report.mean_auc())).unwrap_or((0.0, 0.0));
        {
            let mut j = self.jr();
            let mut updates: Vec<(Role, f64, bool, f64)> = vec![];
            for e in j.entries.iter_mut().filter(|e| e.outcome.is_some() && !e.learned) {
                let o = e.outcome.as_ref().unwrap();
                for v in &e.votes {
                    if v.score.abs() < 0.1 {
                        continue;
                    }
                    let r = if v.score > 0.0 { o.r_long } else { o.r_short };
                    updates.push((v.role, v.score.abs() * (r / 2.0).clamp(-1.0, 1.0), r > 0.0, r));
                }
                e.learned = true;
            }
            let n_updates = updates.len();
            for (role, gain, ok, r) in updates {
                *j.weights.entry(role).or_insert(1.0) *= (eta * gain).exp();
                let st = j.stats.entry(role).or_default();
                st.calls += 1;
                st.correct += ok as u64;
                st.sum_r += r;
            }
            // Normalise to mean 1 and keep every voter in play.
            let mean = j.weights.values().sum::<f64>() / j.weights.len().max(1) as f64;
            if mean > 0.0 {
                for w in j.weights.values_mut() {
                    *w = (*w / mean).clamp(0.2, 3.0);
                }
            }
            if n_updates > 0 || j.skill.is_empty() {
                let snap = j.snapshot(auc, &format!("graded {graded} calls"));
                j.skill.push(snap);
                if j.skill.len() > 2000 {
                    j.skill.remove(0);
                }
            }
            j.save()?;
        }
        let w = {
            let j = self.jr();
            Role::VOTERS.iter().map(|r| format!("{} {:.2}", r.label(), j.weight(*r))).collect::<Vec<_>>().join(", ")
        };
        if graded > 0 {
            let j = self.jr();
            for r in Role::VOTERS {
                let (a, b) = (before.get(&r).copied().unwrap_or(1.0), j.weight(r));
                if (a - b).abs() > 0.005 {
                    self.act(Role::Learner, "learn", format!("{} trust {} {:.2} → {:.2}", r.label(), if b > a { "raised" } else { "lowered" }, a, b));
                }
            }
            if let Some(p) = j.skill.last() {
                self.act(Role::Learner, "learn", format!("Track record: {} of {} proposals right ({:.0}%), recent 20: {:.0}%, average {:+.2}R", (p.hit_rate * p.proposals as f64).round(), p.proposals, p.hit_rate * 100.0, p.recent_hit_rate * 100.0, p.avg_r));
            }
        }
        self.set(Role::Learner, false, format!("graded {graded}; weights: {w}"));
        if graded > 0 {
            self.log(format!("Learner graded {graded} calls; weights now {w}"));
        }
        Ok(graded)
    }

    /// Retrain the Quant's model on liquid S&P 500 / NASDAQ-100 names.
    pub async fn retrain(&self, cfg: &Config) -> Result<()> {
        self.set(Role::Learner, true, "collecting training data");
        let tickers = training_universe(&self.sc, &cfg.daily.universe, cfg.pool.train_symbols).await?;
        self.act(Role::Learner, "fetch", format!("Retraining the Quant: downloading years of daily history for {} liquid stocks", tickers.len()));
        let me = self.clone();
        let progress = move |d: usize, t: usize| {
            me.st().training = Some(format!("downloading history {d}/{t}"));
        };
        self.st().training = Some("downloading history".into());
        let r = ml::train_from_market(self.sc.http(), &tickers, &ml::ForestParams::default(), progress).await;
        self.st().training = None;
        match r {
            Ok(m) => {
                let p = m.save()?;
                let msg = format!(
                    "model retrained on {} bars from {} stocks · out-of-sample AUC (avg of {} years) long {:.3} / short {:.3} · saved {}",
                    m.report.samples, m.report.symbols, m.report.folds.len(), m.report.mean_auc().0, m.report.mean_auc().1, p.display()
                );
                let (al, ash) = m.report.mean_auc();
                let old = self.model.read().ok().and_then(|x| x.as_ref().map(|x| x.report.mean_auc()));
                self.act(Role::Learner, "learn", match old {
                    Some((ol, os)) => format!("Quant retrained on {} bars from {} stocks · AUC long {ol:.3} → {al:.3}, short {os:.3} → {ash:.3} (0.5 = coin flip)", m.report.samples, m.report.symbols),
                    None => format!("Quant trained on {} bars from {} stocks · AUC long {al:.3}, short {ash:.3} (0.5 = coin flip)", m.report.samples, m.report.symbols),
                });
                self.count(|f| f.bars += m.report.samples as u64);
                {
                    let mut j = self.jr();
                    let snap = j.snapshot((al, ash), "model retrained");
                    j.skill.push(snap);
                    let _ = j.save();
                }
                *self.model.write().unwrap_or_else(|e| e.into_inner()) = Some(m);
                self.set(Role::Learner, false, "model retrained");
                self.set(Role::Quant, false, "new model loaded");
                self.log(msg);
                Ok(())
            }
            Err(e) => {
                self.fail(Role::Learner, format!("training failed: {e:#}"));
                Err(e)
            }
        }
    }

    pub fn model_stale(&self, cfg: &PoolCfg) -> bool {
        self.model.read().map(|m| m.as_ref().map(|m| m.age_days() > cfg.retrain_days).unwrap_or(true)).unwrap_or(true)
    }
}

/// Grade an evaluation with the same barriers the model is trained on.
pub fn grade(e: &Entry, bars: &[Bar]) -> Option<Outcome> {
    let start = bars.iter().position(|b| b.t > e.created)?;
    if start + HORIZON > bars.len() {
        // Not finished yet, unless a barrier was already hit.
        let (rl, done_l) = walk(&bars[start..], e.close, e.atr, true);
        let (rs, done_s) = walk(&bars[start..], e.close, e.atr, false);
        if !(done_l && done_s) {
            return None;
        }
        return Some(outcome(rl, rs, e));
    }
    let (rl, _) = walk(&bars[start..start + HORIZON], e.close, e.atr, true);
    let (rs, _) = walk(&bars[start..start + HORIZON], e.close, e.atr, false);
    Some(outcome(rl, rs, e))
}

fn outcome(rl: f64, rs: f64, e: &Entry) -> Outcome {
    let mine = if e.side == "LONG" { rl } else { rs };
    let result = if mine >= TARGET_ATR / STOP_ATR - 1e-9 {
        "target hit"
    } else if mine <= -1.0 + 1e-9 {
        "stopped out"
    } else {
        "timed out"
    };
    Outcome { resolved_at: now(), r_long: (rl * 100.0).round() / 100.0, r_short: (rs * 100.0).round() / 100.0, result: result.into() }
}

/// Returns (R, barrier_hit).
fn walk(bars: &[Bar], entry: f64, atr: f64, long: bool) -> (f64, bool) {
    if !(atr > 0.0) || bars.is_empty() {
        return (0.0, false);
    }
    let (t, s) = if long { (entry + TARGET_ATR * atr, entry - STOP_ATR * atr) } else { (entry - TARGET_ATR * atr, entry + STOP_ATR * atr) };
    for b in bars {
        let (ht, hs) = if long { (b.h >= t, b.l <= s) } else { (b.l <= t, b.h >= s) };
        if hs {
            return (-1.0, true);
        }
        if ht {
            return (TARGET_ATR / STOP_ATR, true);
        }
    }
    let last = bars.last().unwrap().c;
    (if long { (last - entry) / (STOP_ATR * atr) } else { (entry - last) / (STOP_ATR * atr) }, false)
}

/// The most liquid names in the universe (by average dollar volume).
pub async fn training_universe(sc: &Scanner, universe: &[String], n: usize) -> Result<Vec<String>> {
    let p = crate::config::Profile { universe: universe.to_vec(), limit: Some(1000), sort_by: Some("volume".into()), ..Default::default() };
    let (_, mut rows) = sc.scan(&p).await?;
    rows.sort_by(|a, b| {
        let dv = |r: &crate::scanner::Row| r.avg_volume.unwrap_or(0.0) * r.close.unwrap_or(0.0);
        dv(b).partial_cmp(&dv(a)).unwrap_or(std::cmp::Ordering::Equal)
    });
    Ok(rows.into_iter().take(n).map(|r| r.ticker).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn entry(side: &str, created: i64) -> Entry {
        Entry {
            id: "X".into(), created, symbol: "X".into(), ticker: "X".into(), side: side.into(), close: 100.0, atr: 2.0,
            entry: 100.0, stop: 98.0, target: 104.0, shares: 10, risk_usd: 20.0, confidence: 0.5, votes: vec![], proposed: true,
            vetoes: vec![], why: vec![], p_long: None, p_short: None, thesis: None, claude_verdict: None, outcome: None, learned: false,
        }
    }
    fn bars(closes: &[f64]) -> Vec<Bar> {
        closes.iter().enumerate().map(|(i, c)| Bar { t: 1000 + i as i64 * 86_400, o: *c, h: c + 0.5, l: c - 0.5, c: *c, v: 1e6 }).collect()
    }
    #[test]
    fn grades_target_and_stop() {
        let up = bars(&[100.0, 101.0, 102.0, 103.0, 104.0, 105.0, 105.0, 105.0, 105.0, 105.0, 105.0, 105.0]);
        let o = grade(&entry("LONG", 500), &up).unwrap();
        assert_eq!(o.result, "target hit");
        assert_eq!(o.r_long, 2.0);
        assert_eq!(o.r_short, -1.0);
        let o = grade(&entry("SHORT", 500), &up).unwrap();
        assert_eq!(o.result, "stopped out");
        // Too early and no barrier touched: not graded yet.
        let flat = bars(&[100.0, 100.2, 99.9]);
        assert!(grade(&entry("LONG", 500), &flat).is_none());
    }
}
